//! macOS-style integration model: `defaults` preference-domain
//! plist parsing/writing, `open` URL-scheme dispatch table,
//! `pbcopy`/`pbpaste` clipboard abstraction, and osascript
//! tell-block extraction — enough for compat shims.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

// ---------- defaults / plist ----------

/// A parsed `defaults` domain: flat key->value map (plist scalar
/// subset — strings, numbers, bools, arrays flattened).
#[derive(Debug, Clone, Default)]
pub struct DefaultsDomain {
    /// domain name (e.g. "com.apple.finder").
    pub domain: String,
    pub values: BTreeMap<String, PlistValue>,
}

/// Plist scalar values.
#[derive(Debug, Clone, PartialEq)]
pub enum PlistValue {
    String(String),
    Integer(i64),
    Real(f64),
    Boolean(bool),
    /// Array kept as raw items.
    Array(Vec<PlistValue>),
    /// Dict kept nested.
    Dict(BTreeMap<String, PlistValue>),
    /// Data blob (hex).
    Data(Vec<u8>),
    /// Date string.
    Date(String),
}

impl PlistValue {
    /// Render back to plist-ish text.
    pub fn render(&self) -> String {
        match self {
            Self::String(s) => format!("<string>{}</string>", escape_xml(s)),
            Self::Integer(i) => format!("<integer>{i}</integer>"),
            Self::Real(f) => format!("<real>{f}</real>"),
            Self::Boolean(b) => {
                if *b {
                    "<true/>".into()
                } else {
                    "<false/>".into()
                }
            }
            Self::Array(items) => {
                let inner: Vec<String> = items.iter().map(|v| v.render()).collect();
                format!("<array>{}</array>", inner.concat())
            }
            Self::Dict(m) => {
                let inner: Vec<String> = m
                    .iter()
                    .map(|(k, v)| format!("<key>{}</key>{}", escape_xml(k), v.render()))
                    .collect();
                format!("<dict>{}</dict>", inner.concat())
            }
            Self::Data(b) => format!(
                "<data>{}</data>",
                b.iter().map(|x| format!("{x:02x}")).collect::<String>()
            ),
            Self::Date(d) => format!("<date>{d}</date>"),
        }
    }
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Extract the inner XML of a plist dict body.
pub fn parse_plist_dict(xml: &str) -> BTreeMap<String, PlistValue> {
    let mut out = BTreeMap::new();
    let mut rest = xml;
    while let Some(kpos) = rest.find("<key>") {
        let kend = rest[kpos..]
            .find("</key>")
            .map(|e| kpos + e)
            .unwrap_or(rest.len());
        let key = rest[kpos + 5..kend].to_string();
        rest = &rest[kend + 6..];
        // value follows immediately
        let (val, consumed) = parse_value(rest);
        out.insert(key, val);
        rest = &rest[consumed..];
    }
    out
}

/// Parse one plist value element; returns (value, bytes consumed).
fn parse_value(s: &str) -> (PlistValue, usize) {
    let s = s.trim_start();
    let consumed_ws = s.len() - s.trim_start().len();
    let _ = consumed_ws;
    for tag in ["<string>", "<integer>", "<real>", "<date>", "<data>"] {
        if let Some(stripped) = s.strip_prefix(tag) {
            let name = &tag[1..tag.len() - 1];
            let close = format!("</{name}>");
            if let Some(end) = stripped.find(&close) {
                let inner = &stripped[..end];
                let val = match tag {
                    "<string>" => PlistValue::String(unescape_xml(inner)),
                    "<integer>" => PlistValue::Integer(inner.trim().parse().unwrap_or(0)),
                    "<real>" => PlistValue::Real(inner.trim().parse().unwrap_or(0.0)),
                    "<date>" => PlistValue::Date(inner.trim().to_string()),
                    _ => {
                        let hex: String = inner.chars().filter(|c| c.is_ascii_hexdigit()).collect();
                        let bytes = (0..hex.len() / 2)
                            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0))
                            .collect();
                        PlistValue::Data(bytes)
                    }
                };
                return (val, tag.len() + end + close.len());
            }
        }
    }
    if s.starts_with("<true/>") || s.starts_with("<true />") {
        return (PlistValue::Boolean(true), 7);
    }
    if s.starts_with("<false/>") || s.starts_with("<false />") {
        return (PlistValue::Boolean(false), 8);
    }
    if s.starts_with("<array>") {
        if let Some(end) = s.find("</array>") {
            let inner = &s[7..end];
            let items = parse_array_items(inner);
            return (PlistValue::Array(items), end + 8);
        }
    }
    if s.starts_with("<dict>") {
        if let Some(end) = s.find("</dict>") {
            let inner = &s[6..end];
            return (PlistValue::Dict(parse_plist_dict(inner)), end + 7);
        }
    }
    (PlistValue::String(String::new()), 0)
}

fn parse_array_items(inner: &str) -> Vec<PlistValue> {
    let mut items = Vec::new();
    let mut rest = inner;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            break;
        }
        let (v, used) = parse_value(trimmed);
        items.push(v);
        rest = &trimmed[used..];
    }
    items
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

// ---------- open / URL schemes ----------

/// Registered URL scheme handler.
#[derive(Debug, Clone)]
pub struct UrlScheme {
    pub scheme: String,
    /// Handler bundle/app id.
    pub handler: String,
    /// Whether it's a web (http-like) scheme.
    pub is_web: bool,
}

/// Parse `defaults read com.apple.LaunchServices/com.apple.launchservices.secure` LSHandlers output-ish.
/// We model scheme->handler registration simply.
pub fn parse_scheme_handlers(text: &str) -> Vec<UrlScheme> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("scheme:") {
            if let Some((scheme, handler)) = rest.split_once('=') {
                out.push(UrlScheme {
                    scheme: scheme.trim().to_string(),
                    handler: handler.trim().to_string(),
                    is_web: matches!(scheme.trim(), "http" | "https" | "ftp"),
                });
            }
        }
    }
    out
}

/// Resolve a URL to its handler given the scheme table + fallback.
pub fn resolve_handler<'a>(url: &str, handlers: &'a [UrlScheme], web_fallback: &'a str) -> &'a str {
    let scheme = url.split(':').next().unwrap_or("");
    if let Some(h) = handlers.iter().find(|h| h.scheme == scheme) {
        return h.handler.as_str();
    }
    if scheme == "http" || scheme == "https" || scheme == "ftp" {
        web_fallback
    } else {
        "open -a Finder" // default: reveal in Finder
    }
}

// ---------- pbcopy/pbpaste ----------

/// Clipboard abstraction (general pasteboard types).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteboardType {
    /// Plain text.
    String,
    /// RTF.
    Rtf,
    /// HTML.
    Html,
    /// File URL list.
    FileUrls,
    /// TIFF/PNG image.
    Image,
}

impl PasteboardType {
    pub fn utis(self) -> &'static str {
        match self {
            Self::String => "public.utf8-plain-text",
            Self::Rtf => "public.rtf",
            Self::Html => "public.html",
            Self::FileUrls => "public.file-url",
            Self::Image => "public.tiff",
        }
    }
}

/// A clipboard item set (pasteboard write).
#[derive(Debug, Clone, Default)]
pub struct Pasteboard {
    pub items: Vec<PasteboardItem>,
}

#[derive(Debug, Clone)]
pub struct PasteboardItem {
    pub r#type: PasteboardType,
    pub data: Vec<u8>,
}

impl Pasteboard {
    /// Write text to the string type.
    pub fn write_text(&mut self, text: &str) {
        self.items.push(PasteboardItem {
            r#type: PasteboardType::String,
            data: text.as_bytes().to_vec(),
        });
    }

    /// Read back the string-type item (pbpaste semantics).
    pub fn read_text(&self) -> Option<String> {
        self.items
            .iter()
            .find(|i| i.r#type == PasteboardType::String)
            .map(|i| String::from_utf8_lossy(&i.data).into_owned())
    }

    /// Preferred type for a requested UTI list (pasteboard read
    /// negotiation — first declared type wins).
    pub fn preferred_type(&self, requested: &[PasteboardType]) -> Option<PasteboardType> {
        for r in requested {
            if self.items.iter().any(|i| i.r#type == *r) {
                return Some(*r);
            }
        }
        self.items.first().map(|i| i.r#type)
    }
}

// ---------- osascript subset ----------

/// Extract `tell application "X" ... end tell` blocks.
#[derive(Debug, Clone)]
pub struct TellBlock {
    pub app: String,
    /// Inner script lines (verbatim).
    pub body: Vec<String>,
}

/// Parse osascript text for tell blocks (case-insensitive keywords).
pub fn parse_tell_blocks(script: &str) -> Vec<TellBlock> {
    let mut out = Vec::new();
    let mut cur: Option<TellBlock> = None;
    for raw in script.lines() {
        let line = raw.trim();
        let lower = line.to_lowercase();
        if cur.is_none() {
            if lower.starts_with("tell application") {
                let app = line
                    .split_whitespace()
                    .nth(2)
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .to_string();
                cur = Some(TellBlock {
                    app,
                    body: Vec::new(),
                });
            }
        } else {
            if lower == "end tell" {
                out.push(cur.take().unwrap());
            } else {
                cur.as_mut().unwrap().body.push(line.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLIST: &str = r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>ShowPathbar</key><true/>
<key>SidebarWidth</key><integer>220</integer>
<key>Tags</key><array><string>a</string><string>b</string></array>
<key>Zoom</key><real>1.5</real>
<key>Notes</key><string>line1 &amp; &lt;tag&gt;</string>
</dict></plist>"#;

    #[test]
    fn plist_parse() {
        let start = PLIST.find("<dict>").unwrap();
        let end = PLIST.find("</dict>").unwrap();
        let m = parse_plist_dict(&PLIST[start + 6..end]);
        assert_eq!(m["ShowPathbar"], PlistValue::Boolean(true));
        assert_eq!(m["SidebarWidth"], PlistValue::Integer(220));
        assert_eq!(m["Zoom"], PlistValue::Real(1.5));
        if let PlistValue::Array(items) = &m["Tags"] {
            assert_eq!(items.len(), 2);
        } else {
            panic!("Tags not array");
        }
        if let PlistValue::String(s) = &m["Notes"] {
            assert_eq!(s, "line1 & <tag>");
        } else {
            panic!("Notes not string");
        }
        // roundtrip render
        assert!(m["ShowPathbar"].render().contains("<true/>"));
    }

    #[test]
    fn scheme_resolution() {
        let h =
            parse_scheme_handlers("scheme:https=com.brave.Browser\nscheme:ftp=com.apple.finder\n");
        assert_eq!(h.len(), 2);
        assert_eq!(
            resolve_handler("https://x", &h, "com.apple.Safari"),
            "com.brave.Browser"
        );
        assert_eq!(
            resolve_handler("http://x", &h, "com.apple.Safari"),
            "com.apple.Safari"
        );
        assert_eq!(resolve_handler("file:///tmp", &h, "x"), "open -a Finder");
    }

    #[test]
    fn pasteboard() {
        let mut p = Pasteboard::default();
        p.write_text("hello");
        assert_eq!(p.read_text().as_deref(), Some("hello"));
        assert_eq!(
            p.preferred_type(&[PasteboardType::Rtf, PasteboardType::String]),
            Some(PasteboardType::String)
        );
    }

    #[test]
    fn tell_blocks() {
        let script = "tell application \"Finder\"\nactivate\nset w to front window\nend tell\ntell application \"Safari\"\nopen location \"https://x\"\nend tell";
        let blocks = parse_tell_blocks(script);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].app, "Finder");
        assert_eq!(blocks[0].body.len(), 2);
        assert_eq!(blocks[1].app, "Safari");
    }
}
