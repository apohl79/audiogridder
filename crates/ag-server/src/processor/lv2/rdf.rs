//! A tiny triple store over the Turtle files of LV2 bundles.

use std::path::{Path, PathBuf};

use oxrdf::{NamedOrBlankNode, Term};
use oxttl::TurtleParser;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Node {
    Iri(String),
    Blank(String),
    Lit(String),
}

impl Node {
    pub fn iri(s: impl Into<String>) -> Self {
        Node::Iri(s.into())
    }

    pub fn as_iri(&self) -> Option<&str> {
        match self {
            Node::Iri(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_lit(&self) -> Option<&str> {
        match self {
            Node::Lit(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f32(&self) -> Option<f32> {
        match self {
            Node::Lit(s) => s.trim().parse::<f64>().ok().map(|v| v as f32),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct Store {
    triples: Vec<(Node, String, Node)>,
    by_subject: std::collections::HashMap<Node, Vec<usize>>,
    loaded: Vec<PathBuf>,
}

/// `file://` IRI of a path (percent encoding everything but unreserved
/// characters and `/`).
pub fn path_to_iri(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

pub fn iri_to_path(iri: &str) -> Option<PathBuf> {
    let rest = iri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

impl Store {
    /// Parses a Turtle file into the store (once per file).
    pub fn load(&mut self, path: &Path) -> Result<(), String> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if self.loaded.contains(&path) {
            return Ok(());
        }
        self.loaded.push(path.clone());
        let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let file_id = self.loaded.len();
        let parser = TurtleParser::new().with_base_iri(path_to_iri(&path)).map_err(|e| e.to_string())?;
        let blank = |b: &str| Node::Blank(format!("{file_id}:{b}"));
        for t in parser.for_slice(&data) {
            let t = t.map_err(|e| format!("{}: {e}", path.display()))?;
            let s = match &t.subject {
                NamedOrBlankNode::NamedNode(n) => Node::Iri(n.as_str().to_string()),
                NamedOrBlankNode::BlankNode(b) => blank(b.as_str()),
            };
            let o = match &t.object {
                Term::NamedNode(n) => Node::Iri(n.as_str().to_string()),
                Term::BlankNode(b) => blank(b.as_str()),
                Term::Literal(l) => Node::Lit(l.value().to_string()),
                #[allow(unreachable_patterns)]
                _ => continue,
            };
            self.by_subject.entry(s.clone()).or_default().push(self.triples.len());
            self.triples.push((s, t.predicate.as_str().to_string(), o));
        }
        Ok(())
    }

    fn of<'a>(&'a self, s: &Node) -> impl Iterator<Item = &'a (Node, String, Node)> + 'a {
        self.by_subject.get(s).into_iter().flatten().map(move |&i| &self.triples[i])
    }

    pub fn objects<'a>(&'a self, s: &'a Node, p: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.of(s).filter(move |(_, tp, _)| tp == p).map(|(_, _, o)| o)
    }

    pub fn object(&self, s: &Node, p: &str) -> Option<&Node> {
        self.of(s).find(|(_, tp, _)| tp == p).map(|(_, _, o)| o)
    }

    pub fn subjects<'a>(&'a self, p: &'a str, o: &'a Node) -> impl Iterator<Item = &'a Node> + 'a {
        self.triples.iter().filter(move |(_, tp, to)| tp == p && to == o).map(|(s, _, _)| s)
    }

    pub fn has(&self, s: &Node, p: &str, o: &Node) -> bool {
        self.of(s).any(|(_, tp, to)| tp == p && to == o)
    }

    pub fn literal(&self, s: &Node, p: &str) -> Option<String> {
        self.objects(s, p).find_map(|o| o.as_lit().map(str::to_string))
    }

    pub fn number(&self, s: &Node, p: &str) -> Option<f32> {
        self.objects(s, p).find_map(Node::as_f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_query() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("my plugin.ttl");
        std::fs::write(
            &f,
            r#"@prefix lv2: <http://lv2plug.in/ns/lv2core#> .
<urn:x> a lv2:Plugin ; lv2:binary <x.so> ;
    lv2:port [ lv2:index 0 ; lv2:symbol "in" ; lv2:default 0.5 ] , [ lv2:index 1 ] .
"#,
        )
        .unwrap();
        let mut s = Store::default();
        s.load(&f).unwrap();
        s.load(&f).unwrap();
        let x = Node::iri("urn:x");
        assert!(s.has(&x, "http://www.w3.org/1999/02/22-rdf-syntax-ns#type", &Node::iri("http://lv2plug.in/ns/lv2core#Plugin")));
        let bin = s.object(&x, "http://lv2plug.in/ns/lv2core#binary").unwrap().as_iri().unwrap().to_string();
        assert_eq!(iri_to_path(&bin).unwrap(), f.canonicalize().unwrap().parent().unwrap().join("x.so"));
        let ports: Vec<_> = s.objects(&x, "http://lv2plug.in/ns/lv2core#port").collect();
        assert_eq!(ports.len(), 2);
        assert_eq!(s.number(ports[0], "http://lv2plug.in/ns/lv2core#default"), Some(0.5));
        assert_eq!(s.literal(ports[0], "http://lv2plug.in/ns/lv2core#symbol").as_deref(), Some("in"));
    }

    #[test]
    fn iri_paths() {
        let p = Path::new("/a b/c%d.lv2/x.so");
        assert_eq!(iri_to_path(&path_to_iri(p)).unwrap(), p);
    }
}
