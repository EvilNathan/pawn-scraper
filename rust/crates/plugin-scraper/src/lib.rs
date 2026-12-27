//! Plugin pawn-scraper Rust Fase 8 — pengganti pawn-scraper
//! (Sreyas-Sreelal).
//!
//! Clean-room: ditulis dari `pawn/pawnscraper.inc` (13 native,
//! konstanta INVALID_*, versi 22) dan README repo aslinya (contoh
//! pemakaian tiap native). Source Rust plugin asli tidak dibaca.
//!
//! Mesin ditulis sendiri di file ini: parser HTML (tokenizer + DOM,
//! void element, raw-text script/style, entity, recovery tag tak
//! seimbang), mesin CSS selector subset, dan klien HTTP/1.1
//! (redirect, chunked) + HTTPS lewat rustls/webpki-roots (crate yang
//! sama dengan yang dipakai samp-server).
//!
//! Subset selector: grup koma, descendant, `>`, `+`, `~`, compound
//! `tag`/`*`/`#id`/`.class`/`[attr]`/`[attr=v]`/`*=`/`^=`/`$=`/`~=`/
//! `|=`, pseudo `:first-child` `:last-child` `:nth-child(an+b)`
//! `:nth-of-type` `:first-of-type` `:last-of-type` `:empty` `:root`
//! `:not(compound)`. Di luar subset = selector invalid
//! (`INVALID_SELECTOR`), bukan match diam-diam salah.
//!
//! Handle mulai dari 0, invalid = -1 persis konstanta .inc.

use samp_plugin_sdk::{ForwardTarget, Host, NativeCall, Plugin, Value};
#[cfg(feature = "export")]
use samp_plugin_sdk::export_plugin;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PAWN_SCRAPER_VERSION: i32 = 22;
pub const INVALID_HTML_DOC: i32 = -1;
pub const INVALID_SELECTOR: i32 = -1;
pub const INVALID_ATTRIBUTE: i32 = -2;
pub const SCRAPER_ERROR: i32 = -1;
pub const INVALID_HTTP_RESPONSE: i32 = -1;
pub const INVALID_HEADER: i32 = -1;

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 5;

// ---------------------------------------------------------------------------
// DOM + parser HTML
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
    },
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub kind: NodeKind,
    pub children: Vec<usize>,
    pub parent: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub nodes: Vec<Node>,
    /// Indeks node root sintetis `#document`.
    pub root: usize,
}

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Decode entity HTML umum + numerik (`&#65;` `&#x41;`).
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(semi) = tail.find(';').filter(|i| *i <= 12) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semi];
        let decoded: Option<String> = match entity {
            "amp" => Some("&".into()),
            "lt" => Some("<".into()),
            "gt" => Some(">".into()),
            "quot" => Some("\"".into()),
            "apos" => Some("'".into()),
            "nbsp" => Some("\u{00A0}".into()),
            "copy" => Some("©".into()),
            "reg" => Some("®".into()),
            "hellip" => Some("…".into()),
            "mdash" => Some("—".into()),
            "ndash" => Some("–".into()),
            _ => {
                let num = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                };
                num.and_then(char::from_u32).map(|c| c.to_string())
            }
        };
        match decoded {
            Some(d) => {
                out.push_str(&d);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

impl Document {
    pub fn parse(html: &str) -> Document {
        let mut doc = Document {
            nodes: vec![Node {
                kind: NodeKind::Element {
                    tag: "#document".into(),
                    attrs: Vec::new(),
                },
                children: Vec::new(),
                parent: None,
            }],
            root: 0,
        };
        let bytes = html.as_bytes();
        let mut stack: Vec<usize> = vec![0];
        let mut i = 0usize;
        let mut text_start = 0usize;

        fn push_text(doc: &mut Document, stack: &[usize], raw: &str) {
            if raw.is_empty() {
                return;
            }
            let parent = *stack.last().unwrap();
            let idx = doc.nodes.len();
            doc.nodes.push(Node {
                kind: NodeKind::Text(decode_entities(raw)),
                children: Vec::new(),
                parent: Some(parent),
            });
            doc.nodes[parent].children.push(idx);
        }

        while i < bytes.len() {
            if bytes[i] != b'<' {
                i += 1;
                continue;
            }
            // Komentar / doctype / processing instruction.
            if html[i..].starts_with("<!--") {
                push_text(&mut doc, &stack, &html[text_start..i]);
                i = html[i + 4..]
                    .find("-->")
                    .map(|p| i + 4 + p + 3)
                    .unwrap_or(bytes.len());
                text_start = i;
                continue;
            }
            if html[i..].starts_with("<!") || html[i..].starts_with("<?") {
                push_text(&mut doc, &stack, &html[text_start..i]);
                i = html[i..]
                    .find('>')
                    .map(|p| i + p + 1)
                    .unwrap_or(bytes.len());
                text_start = i;
                continue;
            }
            let closing = html[i..].starts_with("</");
            let name_start = if closing { i + 2 } else { i + 1 };
            if name_start >= bytes.len() || !bytes[name_start].is_ascii_alphabetic() {
                i += 1; // '<' literal di teks
                continue;
            }
            push_text(&mut doc, &stack, &html[text_start..i]);
            // Cari '>' penutup tag (hormati quote atribut).
            let mut j = name_start;
            let mut quote: Option<u8> = None;
            while j < bytes.len() {
                match quote {
                    Some(q) if bytes[j] == q => quote = None,
                    Some(_) => {}
                    None if bytes[j] == b'"' || bytes[j] == b'\'' => quote = Some(bytes[j]),
                    None if bytes[j] == b'>' => break,
                    None => {}
                }
                j += 1;
            }
            let tag_inner = &html[name_start..j.min(bytes.len())];
            i = (j + 1).min(bytes.len());
            text_start = i;

            let name_end = tag_inner
                .find(|c: char| c.is_whitespace() || c == '/')
                .unwrap_or(tag_inner.len());
            let tag = tag_inner[..name_end].to_ascii_lowercase();
            if closing {
                // Tutup elemen terbuka terdekat dengan tag ini (recovery
                // tag tak seimbang: elemen di atasnya ikut tertutup).
                if let Some(pos) = stack.iter().rposition(|&idx| {
                    matches!(&doc.nodes[idx].kind, NodeKind::Element { tag: t, .. } if *t == tag)
                }) {
                    if pos > 0 {
                        stack.truncate(pos);
                    }
                }
                continue;
            }
            // Elemen blok menutup <p> terbuka (aturan HTML5).
            if matches!(
                tag.as_str(),
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "div"
                    | "dl"
                    | "fieldset"
                    | "figure"
                    | "footer"
                    | "form"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "hr"
                    | "main"
                    | "nav"
                    | "ol"
                    | "pre"
                    | "section"
                    | "table"
                    | "ul"
            ) {
                if let Some(&top) = stack.last() {
                    if matches!(&doc.nodes[top].kind, NodeKind::Element { tag: t, .. } if t == "p")
                    {
                        stack.pop();
                    }
                }
            }
            let self_closing = tag_inner.trim_end().ends_with('/');
            let attrs = parse_attrs(&tag_inner[name_end..]);
            let parent = *stack.last().unwrap();
            let idx = doc.nodes.len();
            doc.nodes.push(Node {
                kind: NodeKind::Element {
                    tag: tag.clone(),
                    attrs,
                },
                children: Vec::new(),
                parent: Some(parent),
            });
            doc.nodes[parent].children.push(idx);
            if self_closing || VOID_ELEMENTS.contains(&tag.as_str()) {
                continue;
            }
            if tag == "script" || tag == "style" {
                // Raw text sampai tag penutupnya.
                let close = format!("</{tag}");
                let end = html[i..]
                    .to_ascii_lowercase()
                    .find(&close)
                    .map(|p| i + p)
                    .unwrap_or(bytes.len());
                if end > i {
                    let tidx = doc.nodes.len();
                    doc.nodes.push(Node {
                        kind: NodeKind::Text(html[i..end].to_owned()),
                        children: Vec::new(),
                        parent: Some(idx),
                    });
                    doc.nodes[idx].children.push(tidx);
                }
                i = html[end..]
                    .find('>')
                    .map(|p| end + p + 1)
                    .unwrap_or(bytes.len());
                text_start = i;
                continue;
            }
            // Elemen yang implisit menutup saudara sejenis (p, li, tr, td...).
            if matches!(tag.as_str(), "p" | "li" | "tr" | "td" | "th" | "option") {
                if let Some(&top) = stack.last() {
                    if matches!(&doc.nodes[top].kind, NodeKind::Element { tag: t, .. } if *t == tag)
                    {
                        stack.pop();
                        // Parent berubah: pindahkan node ke parent baru.
                        let new_parent = *stack.last().unwrap();
                        doc.nodes[parent].children.retain(|c| *c != idx);
                        doc.nodes[idx].parent = Some(new_parent);
                        doc.nodes[new_parent].children.push(idx);
                    }
                }
            }
            stack.push(idx);
        }
        push_text(&mut doc, &stack, &html[text_start..]);
        doc
    }

    pub fn tag(&self, idx: usize) -> Option<&str> {
        match &self.nodes.get(idx)?.kind {
            NodeKind::Element { tag, .. } => Some(tag),
            NodeKind::Text(_) => None,
        }
    }

    pub fn attr(&self, idx: usize, name: &str) -> Option<&str> {
        match &self.nodes.get(idx)?.kind {
            NodeKind::Element { attrs, .. } => attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str()),
            NodeKind::Text(_) => None,
        }
    }

    /// Teks gabungan semua keturunan (seperti `Element.text()` scraper).
    pub fn text_content(&self, idx: usize) -> String {
        let mut out = String::new();
        fn walk(doc: &Document, idx: usize, out: &mut String) {
            match &doc.nodes[idx].kind {
                NodeKind::Text(t) => out.push_str(t),
                NodeKind::Element { .. } => {
                    for &child in &doc.nodes[idx].children {
                        walk(doc, child, out);
                    }
                }
            }
        }
        walk(self, idx, &mut out);
        out
    }

    fn element_children(&self, idx: usize) -> Vec<usize> {
        self.nodes[idx]
            .children
            .iter()
            .copied()
            .filter(|c| self.tag(*c).is_some())
            .collect()
    }

    fn prev_element_sibling(&self, idx: usize) -> Option<usize> {
        let parent = self.nodes[idx].parent?;
        let siblings = self.element_children(parent);
        let pos = siblings.iter().position(|s| *s == idx)?;
        pos.checked_sub(1).map(|p| siblings[p])
    }
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if start == i {
            i += 1;
            continue;
        }
        let name = s[start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                value = decode_entities(&s[vstart..i]);
                i = (i + 1).min(bytes.len());
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = decode_entities(&s[vstart..i]);
            }
        }
        attrs.push((name, value));
    }
    attrs
}

// ---------------------------------------------------------------------------
// CSS selector
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum AttrOp {
    Exists,
    Eq(String),
    Contains(String),
    Prefix(String),
    Suffix(String),
    Word(String),
    Dash(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Pseudo {
    FirstChild,
    LastChild,
    NthChild(i32, i32), // an+b
    FirstOfType,
    LastOfType,
    NthOfType(i32, i32),
    Empty,
    Root,
    Not(Box<Compound>),
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Compound {
    tag: Option<String>, // None = universal/tidak disebut
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<(String, AttrOp)>,
    pseudos: Vec<Pseudo>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Sibling,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    /// Grup koma; tiap grup = rantai (combinator ke kiri, compound)
    /// dari kiri ke kanan, elemen pertama combinator-nya Descendant.
    groups: Vec<Vec<(Combinator, Compound)>>,
}

struct SelParser<'a> {
    chars: Vec<char>,
    pos: usize,
    _src: &'a str,
}

impl SelParser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }
    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_whitespace()) {
            self.pos += 1;
        }
        self.pos > start
    }
    fn ident(&mut self) -> Option<String> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            self.pos += 1;
        }
        if self.pos == start {
            None
        } else {
            Some(self.chars[start..self.pos].iter().collect())
        }
    }
    fn string(&mut self) -> Option<String> {
        match self.peek() {
            Some(q @ ('"' | '\'')) => {
                self.pos += 1;
                let start = self.pos;
                while self.peek().is_some_and(|c| c != q) {
                    self.pos += 1;
                }
                let s: String = self.chars[start..self.pos].iter().collect();
                if self.bump() != Some(q) {
                    return None;
                }
                Some(s)
            }
            _ => self.ident(),
        }
    }

    fn compound(&mut self) -> Option<Compound> {
        let mut c = Compound::default();
        let mut any = false;
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                any = true;
            }
            Some(ch) if ch.is_ascii_alphabetic() => {
                c.tag = Some(self.ident()?.to_ascii_lowercase());
                any = true;
            }
            _ => {}
        }
        loop {
            match self.peek() {
                Some('#') => {
                    self.pos += 1;
                    c.id = Some(self.ident()?);
                    any = true;
                }
                Some('.') => {
                    self.pos += 1;
                    c.classes.push(self.ident()?);
                    any = true;
                }
                Some('[') => {
                    self.pos += 1;
                    self.skip_ws();
                    let name = self.ident()?.to_ascii_lowercase();
                    self.skip_ws();
                    let op = match self.peek() {
                        Some(']') => AttrOp::Exists,
                        Some('=') => {
                            self.pos += 1;
                            self.skip_ws();
                            AttrOp::Eq(self.string()?)
                        }
                        Some(opch @ ('*' | '^' | '$' | '~' | '|')) => {
                            self.pos += 1;
                            if self.bump() != Some('=') {
                                return None;
                            }
                            self.skip_ws();
                            let v = self.string()?;
                            match opch {
                                '*' => AttrOp::Contains(v),
                                '^' => AttrOp::Prefix(v),
                                '$' => AttrOp::Suffix(v),
                                '~' => AttrOp::Word(v),
                                _ => AttrOp::Dash(v),
                            }
                        }
                        _ => return None,
                    };
                    self.skip_ws();
                    // Flag case-insensitive i/s diabaikan (diterima).
                    if matches!(self.peek(), Some('i' | 'I' | 's' | 'S')) {
                        self.pos += 1;
                        self.skip_ws();
                    }
                    if self.bump() != Some(']') {
                        return None;
                    }
                    c.attrs.push((name, op));
                    any = true;
                }
                Some(':') => {
                    self.pos += 1;
                    if self.peek() == Some(':') {
                        return None; // pseudo-element tidak didukung
                    }
                    let name = self.ident()?.to_ascii_lowercase();
                    let pseudo = match name.as_str() {
                        "first-child" => Pseudo::FirstChild,
                        "last-child" => Pseudo::LastChild,
                        "first-of-type" => Pseudo::FirstOfType,
                        "last-of-type" => Pseudo::LastOfType,
                        "empty" => Pseudo::Empty,
                        "root" => Pseudo::Root,
                        "nth-child" | "nth-of-type" => {
                            if self.bump() != Some('(') {
                                return None;
                            }
                            let start = self.pos;
                            while self.peek().is_some_and(|ch| ch != ')') {
                                self.pos += 1;
                            }
                            let arg: String = self.chars[start..self.pos].iter().collect();
                            if self.bump() != Some(')') {
                                return None;
                            }
                            let (a, b) = parse_nth(&arg)?;
                            if name == "nth-child" {
                                Pseudo::NthChild(a, b)
                            } else {
                                Pseudo::NthOfType(a, b)
                            }
                        }
                        "not" => {
                            if self.bump() != Some('(') {
                                return None;
                            }
                            self.skip_ws();
                            let inner = self.compound()?;
                            self.skip_ws();
                            if self.bump() != Some(')') {
                                return None;
                            }
                            Pseudo::Not(Box::new(inner))
                        }
                        _ => return None,
                    };
                    c.pseudos.push(pseudo);
                    any = true;
                }
                _ => break,
            }
        }
        if any {
            Some(c)
        } else {
            None
        }
    }
}

fn parse_nth(arg: &str) -> Option<(i32, i32)> {
    let s: String = arg
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    match s.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        _ => {}
    }
    if let Some(npos) = s.find('n') {
        let a_part = &s[..npos];
        let a = match a_part {
            "" | "+" => 1,
            "-" => -1,
            v => v.parse().ok()?,
        };
        let b_part = &s[npos + 1..];
        let b = if b_part.is_empty() {
            0
        } else {
            b_part.parse().ok()?
        };
        Some((a, b))
    } else {
        Some((0, s.parse().ok()?))
    }
}

impl Selector {
    pub fn parse(src: &str) -> Option<Selector> {
        let mut p = SelParser {
            chars: src.chars().collect(),
            pos: 0,
            _src: src,
        };
        let mut groups = Vec::new();
        loop {
            p.skip_ws();
            let mut chain = vec![(Combinator::Descendant, p.compound()?)];
            loop {
                let had_ws = p.skip_ws();
                match p.peek() {
                    Some('>') | Some('+') | Some('~') => {
                        let comb = match p.bump().unwrap() {
                            '>' => Combinator::Child,
                            '+' => Combinator::Adjacent,
                            _ => Combinator::Sibling,
                        };
                        p.skip_ws();
                        chain.push((comb, p.compound()?));
                    }
                    Some(',') | None => break,
                    Some(_) if had_ws => {
                        chain.push((Combinator::Descendant, p.compound()?));
                    }
                    _ => return None,
                }
            }
            groups.push(chain);
            p.skip_ws();
            match p.peek() {
                Some(',') => {
                    p.pos += 1;
                }
                None => break,
                _ => return None,
            }
        }
        if groups.is_empty() {
            None
        } else {
            Some(Selector { groups })
        }
    }

    /// Semua elemen yang cocok, urutan dokumen, tanpa duplikat.
    pub fn select(&self, doc: &Document) -> Vec<usize> {
        let mut out = Vec::new();
        for idx in 0..doc.nodes.len() {
            if doc.tag(idx).is_none() || idx == doc.root {
                continue;
            }
            if self
                .groups
                .iter()
                .any(|chain| matches_chain(doc, idx, chain, chain.len() - 1))
            {
                out.push(idx);
            }
        }
        out
    }
}

fn matches_chain(doc: &Document, idx: usize, chain: &[(Combinator, Compound)], pos: usize) -> bool {
    if !matches_compound(doc, idx, &chain[pos].1) {
        return false;
    }
    if pos == 0 {
        return true;
    }
    match chain[pos].0 {
        Combinator::Child => match doc.nodes[idx].parent {
            Some(parent) if parent != doc.root => matches_chain(doc, parent, chain, pos - 1),
            // Parent root: compound kiri hanya cocok bila :root dsb;
            // root sintetis tidak pernah match compound biasa.
            _ => false,
        },
        Combinator::Descendant => {
            let mut cur = doc.nodes[idx].parent;
            while let Some(parent) = cur {
                if parent == doc.root {
                    break;
                }
                if matches_chain(doc, parent, chain, pos - 1) {
                    return true;
                }
                cur = doc.nodes[parent].parent;
            }
            false
        }
        Combinator::Adjacent => match doc.prev_element_sibling(idx) {
            Some(prev) => matches_chain(doc, prev, chain, pos - 1),
            None => false,
        },
        Combinator::Sibling => {
            let mut cur = doc.prev_element_sibling(idx);
            while let Some(prev) = cur {
                if matches_chain(doc, prev, chain, pos - 1) {
                    return true;
                }
                cur = doc.prev_element_sibling(prev);
            }
            false
        }
    }
}

fn nth_matches(a: i32, b: i32, index1: i32) -> bool {
    if a == 0 {
        index1 == b
    } else {
        let diff = index1 - b;
        diff % a == 0 && diff / a >= 0
    }
}

fn matches_compound(doc: &Document, idx: usize, c: &Compound) -> bool {
    let Some(tag) = doc.tag(idx) else {
        return false;
    };
    if let Some(want) = &c.tag {
        if tag != want {
            return false;
        }
    }
    if let Some(id) = &c.id {
        if doc.attr(idx, "id") != Some(id.as_str()) {
            return false;
        }
    }
    if !c.classes.is_empty() {
        let class_attr = doc.attr(idx, "class").unwrap_or("");
        let have: Vec<&str> = class_attr.split_whitespace().collect();
        if !c.classes.iter().all(|want| have.contains(&want.as_str())) {
            return false;
        }
    }
    for (name, op) in &c.attrs {
        let value = doc.attr(idx, name);
        let ok = match (op, value) {
            (AttrOp::Exists, Some(_)) => true,
            (AttrOp::Eq(want), Some(v)) => v == want,
            (AttrOp::Contains(want), Some(v)) => !want.is_empty() && v.contains(want.as_str()),
            (AttrOp::Prefix(want), Some(v)) => !want.is_empty() && v.starts_with(want.as_str()),
            (AttrOp::Suffix(want), Some(v)) => !want.is_empty() && v.ends_with(want.as_str()),
            (AttrOp::Word(want), Some(v)) => v.split_whitespace().any(|w| w == want),
            (AttrOp::Dash(want), Some(v)) => v == want || v.starts_with(&format!("{want}-")),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    for pseudo in &c.pseudos {
        let ok = match pseudo {
            Pseudo::Root => doc.nodes[idx].parent == Some(doc.root),
            Pseudo::Empty => doc.nodes[idx]
                .children
                .iter()
                .all(|ch| matches!(&doc.nodes[*ch].kind, NodeKind::Text(t) if t.is_empty())),
            Pseudo::Not(inner) => !matches_compound(doc, idx, inner),
            Pseudo::FirstChild | Pseudo::LastChild | Pseudo::NthChild(..) => {
                let Some(parent) = doc.nodes[idx].parent else {
                    return false;
                };
                let siblings = doc.element_children(parent);
                let pos = siblings.iter().position(|s| *s == idx).unwrap() as i32 + 1;
                match pseudo {
                    Pseudo::FirstChild => pos == 1,
                    Pseudo::LastChild => pos as usize == siblings.len(),
                    Pseudo::NthChild(a, b) => nth_matches(*a, *b, pos),
                    _ => unreachable!(),
                }
            }
            Pseudo::FirstOfType | Pseudo::LastOfType | Pseudo::NthOfType(..) => {
                let Some(parent) = doc.nodes[idx].parent else {
                    return false;
                };
                let siblings: Vec<usize> = doc
                    .element_children(parent)
                    .into_iter()
                    .filter(|s| doc.tag(*s) == Some(tag))
                    .collect();
                let pos = siblings.iter().position(|s| *s == idx).unwrap() as i32 + 1;
                match pseudo {
                    Pseudo::FirstOfType => pos == 1,
                    Pseudo::LastOfType => pos as usize == siblings.len(),
                    Pseudo::NthOfType(a, b) => nth_matches(*a, *b, pos),
                    _ => unreachable!(),
                }
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// HTTP(S) client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Option<ParsedUrl> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(p) => (&rest[..p], &rest[p..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let port = stripped[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(if https { 443 } else { 80 });
        (host.to_owned(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h.to_owned(), p.parse().ok()?)
    } else {
        (authority.to_owned(), if https { 443 } else { 80 })
    };
    if host.is_empty() {
        return None;
    }
    Some(ParsedUrl {
        https,
        host,
        port,
        path: path.to_owned(),
    })
}

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Option<String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Some(location.to_owned());
    }
    let scheme = if base.https { "https" } else { "http" };
    if let Some(rest) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{rest}"));
    }
    if location.starts_with('/') {
        return Some(format!(
            "{scheme}://{}:{}{}",
            base.host, base.port, location
        ));
    }
    // Relatif terhadap direktori path saat ini.
    let dir = base.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    Some(format!(
        "{scheme}://{}:{}{}/{}",
        base.host, base.port, dir, location
    ))
}

/// Satu request GET (tanpa redirect). `headers` = pasangan dari
/// CreateHeader.
fn http_get_once(url: &ParsedUrl, headers: &[(String, String)]) -> Result<HttpResponse, String> {
    let addr = format!("{}:{}", url.host, url.port);
    let sock_addr = std::net::ToSocketAddrs::to_socket_addrs(&addr.as_str())
        .map_err(|e| format!("resolve {}: {e}", url.host))?
        .next()
        .ok_or_else(|| format!("resolve {}: kosong", url.host))?;
    let mut tcp = TcpStream::connect_timeout(&sock_addr, HTTP_TIMEOUT)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    tcp.set_read_timeout(Some(HTTP_TIMEOUT)).ok();
    tcp.set_write_timeout(Some(HTTP_TIMEOUT)).ok();

    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: pawn-scraper-rust/0.1\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        url.path, url.host
    );
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            continue;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    let raw: Vec<u8> = if url.https {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from(url.host.clone())
            .map_err(|_| format!("hostname TLS tidak valid: {}", url.host))?;
        let mut conn = rustls::ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| format!("TLS: {e}"))?;
        let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("TLS write: {e}"))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > MAX_BODY_BYTES + 65536 {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(format!("TLS read: {e}")),
            }
        }
        buf
    } else {
        tcp.write_all(req.as_bytes())
            .map_err(|e| format!("write: {e}"))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match tcp.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > MAX_BODY_BYTES + 65536 {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) && !buf.is_empty() =>
                {
                    break
                }
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        buf
    };
    parse_http_response(&raw)
}

pub fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("response tanpa header terminator")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status_line = lines.next().ok_or("response kosong")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("status line rusak: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    let mut body_bytes = &raw[split + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let decoded;
    if chunked {
        decoded = decode_chunked(body_bytes);
        body_bytes = &decoded;
    }
    if body_bytes.len() > MAX_BODY_BYTES {
        body_bytes = &body_bytes[..MAX_BODY_BYTES];
    }
    Ok(HttpResponse {
        status,
        headers,
        body: String::from_utf8_lossy(body_bytes).into_owned(),
    })
}

fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let Some(line_end) = data[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&data[i..i + line_end]).into_owned();
        let size =
            usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        i += line_end + 2;
        if size == 0 {
            break;
        }
        let end = (i + size).min(data.len());
        out.extend_from_slice(&data[i..end]);
        i = end + 2; // CRLF sesudah chunk
    }
    out
}

/// GET dengan redirect (301/302/303/307/308 + Location).
pub fn http_get(url: &str, headers: &[(String, String)]) -> Result<HttpResponse, String> {
    let mut current = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = parse_url(&current).ok_or_else(|| format!("URL tidak valid: {current}"))?;
        let response = http_get_once(&parsed, headers)?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(location) = response
                .headers
                .iter()
                .find(|(k, _)| k == "location")
                .map(|(_, v)| v.clone())
            {
                current = resolve_redirect(&parsed, &location)
                    .ok_or_else(|| format!("redirect rusak: {location}"))?;
                continue;
            }
        }
        return Ok(response);
    }
    Err("terlalu banyak redirect".into())
}

// ---------------------------------------------------------------------------
// Store + natives
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct ScraperStore {
    pub docs: HashMap<i32, Document>,
    pub selectors: HashMap<i32, Selector>,
    pub responses: HashMap<i32, HttpResponse>,
    pub headers: HashMap<i32, Vec<(String, String)>>,
    next_doc: i32,
    next_selector: i32,
    next_response: i32,
    next_header: i32,
}

impl ScraperStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse_html(&mut self, html: &str) -> i32 {
        if html.trim().is_empty() {
            return INVALID_HTML_DOC;
        }
        let id = self.next_doc;
        self.next_doc += 1;
        self.docs.insert(id, Document::parse(html));
        id
    }

    pub fn parse_selector(&mut self, src: &str) -> i32 {
        match Selector::parse(src) {
            Some(sel) => {
                let id = self.next_selector;
                self.next_selector += 1;
                self.selectors.insert(id, sel);
                id
            }
            None => INVALID_SELECTOR,
        }
    }

    pub fn create_header(&mut self, pairs: Vec<(String, String)>) -> i32 {
        if pairs.is_empty() {
            return INVALID_HEADER;
        }
        let id = self.next_header;
        self.next_header += 1;
        self.headers.insert(id, pairs);
        id
    }

    pub fn add_response(&mut self, response: HttpResponse) -> i32 {
        let id = self.next_response;
        self.next_response += 1;
        self.responses.insert(id, response);
        id
    }

    /// Elemen ke-`idx` hasil selector: (nama, teks, attr).
    pub fn nth_element(&self, doc: i32, selector: i32, idx: i32) -> Option<(&Document, usize)> {
        if idx < 0 {
            return None;
        }
        let doc = self.docs.get(&doc)?;
        let sel = self.selectors.get(&selector)?;
        let matches = sel.select(doc);
        matches.get(idx as usize).map(|node| (doc, *node))
    }
}

fn truncate_to(s: &str, size: i32) -> String {
    if size <= 1 {
        return String::new();
    }
    s.chars().take((size - 1) as usize).collect()
}

#[derive(Default)]
pub struct ScraperPlugin {
    store: Arc<Mutex<ScraperStore>>,
}

impl Plugin for ScraperPlugin {
    fn name(&self) -> &'static str {
        "pawn-scraper"
    }
    fn version(&self) -> &'static str {
        "0.1.0"
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        let st = &self.store;
        macro_rules! reg {
            ($name:literal, $sig:literal, $body:expr) => {{
                let state = st.clone();
                host.register_native($name, $sig, move |call| {
                    let state = &state;
                    $body(call, state)
                })
                .map_err(|e| format!("{} gagal daftar: {e}", $name))?;
            }};
        }

        reg!("ParseHtmlDocument", "s", |call: &mut NativeCall,
                                        state: &Arc<
            Mutex<ScraperStore>,
        >| {
            state.lock().unwrap().parse_html(&call.string(0))
        });
        reg!("ResponseParseHtml", "i", |call: &mut NativeCall,
                                        state: &Arc<
            Mutex<ScraperStore>,
        >| {
            let mut s = state.lock().unwrap();
            match s.responses.get(&call.cell(0)).map(|r| r.body.clone()) {
                Some(body) => s.parse_html(&body),
                None => INVALID_HTML_DOC,
            }
        });
        reg!(
            "HttpGet",
            "si",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                let url = call.string(0);
                let headers = state
                    .lock()
                    .unwrap()
                    .headers
                    .get(&call.cell(1))
                    .cloned()
                    .unwrap_or_default();
                // Sinkron seperti aslinya (memblokir main thread).
                match http_get(&url, &headers) {
                    Ok(response) => state.lock().unwrap().add_response(response),
                    Err(e) => {
                        call.host().log_warn(&format!("HttpGet {url} gagal: {e}"));
                        INVALID_HTTP_RESPONSE
                    }
                }
            }
        );
        reg!("HttpGetThreaded", "issi", |call: &mut NativeCall,
                                         state: &Arc<
            Mutex<ScraperStore>,
        >| {
            let playerid = call.cell(0);
            let callback = call.string(1);
            let url = call.string(2);
            if callback.trim().is_empty() {
                return 0;
            }
            let headers = state
                .lock()
                .unwrap()
                .headers
                .get(&call.cell(3))
                .cloned()
                .unwrap_or_default();
            let host = call.host();
            let state = state.clone();
            host.spawn_async(move || {
                let result = http_get(&url, &headers);
                host.post_main_thread(move || {
                    let response_id = match result {
                        Ok(response) => state.lock().unwrap().add_response(response),
                        Err(e) => {
                            host.log_warn(&format!("HttpGetThreaded {url} gagal: {e}"));
                            INVALID_HTTP_RESPONSE
                        }
                    };
                    let _ = host.call_forward(
                        ForwardTarget::All,
                        &callback,
                        "ii",
                        &[Value::Cell(playerid), Value::Cell(response_id)],
                    );
                });
            });
            1
        });
        reg!(
            "ParseSelector",
            "s",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                state.lock().unwrap().parse_selector(&call.string(0))
            }
        );
        reg!(
            "CreateHeader",
            "v",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                let mut pairs = Vec::new();
                let mut i = 0;
                while i + 1 < call.arg_count() {
                    pairs.push((call.string(i), call.string(i + 1)));
                    i += 2;
                }
                state.lock().unwrap().create_header(pairs)
            }
        );
        reg!("GetNthElementName", "iiiSi", |call: &mut NativeCall,
                                            state: &Arc<
            Mutex<ScraperStore>,
        >| {
            let s = state.lock().unwrap();
            match s.nth_element(call.cell(0), call.cell(1), call.cell(2)) {
                Some((doc, node)) => {
                    let name = truncate_to(doc.tag(node).unwrap_or(""), call.cell(4));
                    drop(s);
                    call.write_string(3, &name);
                    1
                }
                None => 0,
            }
        });
        reg!("GetNthElementText", "iiiSi", |call: &mut NativeCall,
                                            state: &Arc<
            Mutex<ScraperStore>,
        >| {
            let s = state.lock().unwrap();
            match s.nth_element(call.cell(0), call.cell(1), call.cell(2)) {
                Some((doc, node)) => {
                    let text = truncate_to(&doc.text_content(node), call.cell(4));
                    drop(s);
                    call.write_string(3, &text);
                    1
                }
                None => 0,
            }
        });
        reg!("GetNthElementAttrVal", "iiisSi", |call: &mut NativeCall,
                                                state: &Arc<
            Mutex<ScraperStore>,
        >| {
            let s = state.lock().unwrap();
            match s.nth_element(call.cell(0), call.cell(1), call.cell(2)) {
                Some((doc, node)) => match doc.attr(node, &call.string(3)) {
                    Some(value) => {
                        let value = truncate_to(value, call.cell(5));
                        drop(s);
                        call.write_string(4, &value);
                        1
                    }
                    None => 0,
                },
                None => 0,
            }
        });
        reg!(
            "DeleteHtml",
            "i",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                state.lock().unwrap().docs.remove(&call.cell(0)).is_some() as i32
            }
        );
        reg!(
            "DeleteSelector",
            "i",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                state
                    .lock()
                    .unwrap()
                    .selectors
                    .remove(&call.cell(0))
                    .is_some() as i32
            }
        );
        reg!(
            "DeleteResponse",
            "i",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                state
                    .lock()
                    .unwrap()
                    .responses
                    .remove(&call.cell(0))
                    .is_some() as i32
            }
        );
        reg!(
            "DeleteHeader",
            "i",
            |call: &mut NativeCall, state: &Arc<Mutex<ScraperStore>>| {
                state
                    .lock()
                    .unwrap()
                    .headers
                    .remove(&call.cell(0))
                    .is_some() as i32
            }
        );
        Ok(())
    }
}

#[cfg(feature = "export")]
export_plugin!(ScraperPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    const README_HTML: &str = "<!DOCTYPE html><meta charset=\"utf-8\"><title>Hello, world!</title><h1 class=\"foo\">Hello, <i>world!</i></h1>";

    #[test]
    fn contoh_readme() {
        let mut s = ScraperStore::new();
        let doc = s.parse_html(README_HTML);
        assert_ne!(doc, INVALID_HTML_DOC);
        let sel_i = s.parse_selector("i");
        let (d, node) = s.nth_element(doc, sel_i, 0).unwrap();
        assert_eq!(d.tag(node), Some("i"));
        assert!(s.nth_element(doc, sel_i, 1).is_none());
        let sel_h1 = s.parse_selector("h1.foo");
        let (d, node) = s.nth_element(doc, sel_h1, 0).unwrap();
        assert_eq!(d.text_content(node), "Hello, world!");
        assert_eq!(d.attr(node, "class"), Some("foo"));
        let sel_desc = s.parse_selector("h1 .foo");
        assert!(
            s.nth_element(doc, sel_desc, 0).is_none(),
            ".foo bukan keturunan h1"
        );
        assert_eq!(s.docs.remove(&doc).is_some() as i32, 1);
        assert_eq!(s.docs.remove(&doc).is_some() as i32, 0);
    }

    #[test]
    fn selector_subset() {
        let html = r#"<div id="main"><p class="a">satu</p><p class="b x">dua</p><span data-n="42">tiga</span><ul><li>1</li><li>2</li><li>3</li></ul><a href="https://example.com/x">link</a></div>"#;
        let doc = Document::parse(html);
        let texts = |sel: &str| -> Vec<String> {
            Selector::parse(sel)
                .unwrap_or_else(|| panic!("selector {sel} harus valid"))
                .select(&doc)
                .iter()
                .map(|n| doc.text_content(*n))
                .collect()
        };
        assert_eq!(texts("#main p"), ["satu", "dua"]);
        assert_eq!(texts("div > p.b"), ["dua"]);
        assert_eq!(texts("p + span"), ["tiga"]);
        assert_eq!(texts("p ~ a"), ["link"]);
        assert_eq!(texts("p, span"), ["satu", "dua", "tiga"]);
        assert_eq!(texts("[data-n='42']"), ["tiga"]);
        assert_eq!(texts("a[href^='https']"), ["link"]);
        assert_eq!(texts("a[href$='/x']"), ["link"]);
        assert_eq!(texts("[class~=x]"), ["dua"]);
        assert_eq!(texts("li:first-child"), ["1"]);
        assert_eq!(texts("li:last-child"), ["3"]);
        assert_eq!(texts("li:nth-child(2)"), ["2"]);
        assert_eq!(texts("li:nth-child(odd)"), ["1", "3"]);
        assert_eq!(texts("li:nth-child(2n)"), ["2"]);
        assert_eq!(texts("p:nth-of-type(2)"), ["dua"]);
        assert_eq!(texts("p:not(.a)"), ["dua"]);
        assert_eq!(texts("* > ul"), ["123"]);
        assert!(Selector::parse("p >> span").is_none());
        assert!(Selector::parse("p:unknown").is_none());
        assert!(Selector::parse("").is_none());
        assert!(Selector::parse("[href").is_none());
    }

    #[test]
    fn parser_recovery_dan_entity() {
        let doc = Document::parse("<p>satu<p>dua &amp; tiga<br>empat<div><b>tebal</div>lima");
        let sel = Selector::parse("p").unwrap();
        let ps = sel.select(&doc);
        assert_eq!(ps.len(), 2, "p implisit menutup p sebelumnya");
        assert_eq!(doc.text_content(ps[1]), "dua & tigaempat");
        assert_eq!(
            decode_entities("&#65;&#x42;&lt;&nbsp;x&unknown;"),
            "AB<\u{00A0}x&unknown;"
        );
        let doc2 = Document::parse("<script>if (a<b) { x(); }</script><p>ok</p>");
        let scripts = Selector::parse("script").unwrap().select(&doc2);
        assert_eq!(doc2.text_content(scripts[0]), "if (a<b) { x(); }");
        assert_eq!(Selector::parse("p").unwrap().select(&doc2).len(), 1);
    }

    #[test]
    fn header_dan_handle_invalid() {
        let mut s = ScraperStore::new();
        assert_eq!(s.create_header(vec![]), INVALID_HEADER);
        let h = s.create_header(vec![("User-Agent".into(), "Mozilla/5.0".into())]);
        assert_eq!(h, 0);
        assert_eq!(s.headers.remove(&h).is_some() as i32, 1);
        assert_eq!(s.parse_html("   "), INVALID_HTML_DOC);
        assert_eq!(s.parse_selector(">>>"), INVALID_SELECTOR);
        assert!(s.nth_element(99, 99, 0).is_none());
    }

    #[test]
    fn http_parse_dan_chunked() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, "hello world");
        assert!(parse_http_response(b"garbage").is_err());
    }

    #[test]
    fn http_get_server_lokal_redirect_dan_header() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            // Request 1: redirect relatif.
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(
                req.contains("X-Test: halo"),
                "header CreateHeader terkirim: {req}"
            );
            stream
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: /tujuan\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            drop(stream);
            // Request 2: tujuan.
            let (mut stream, _) = listener.accept().unwrap();
            let n = stream.read(&mut buf).unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).contains("GET /tujuan"));
            let body = "<h1 class=\"foo\">Hello, <i>world!</i></h1>";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .unwrap();
        });
        let resp = http_get(
            &format!("http://127.0.0.1:{port}/awal"),
            &[("X-Test".into(), "halo".into())],
        )
        .unwrap();
        assert_eq!(resp.status, 200);
        let mut s = ScraperStore::new();
        let rid = s.add_response(resp);
        let doc = {
            let body = s.responses[&rid].body.clone();
            s.parse_html(&body)
        };
        let sel = s.parse_selector("h1.foo");
        let (d, node) = s.nth_element(doc, sel, 0).unwrap();
        assert_eq!(d.text_content(node), "Hello, world!");
        handle.join().unwrap();
        assert!(http_get("ftp://example.com", &[]).is_err());
        assert!(http_get("bukan url", &[]).is_err());
    }
}
