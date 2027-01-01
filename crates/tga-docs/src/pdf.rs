//! `.pdf`: the text layer, when there is one.
//!
//! Two things about PDFs that the other two formats do not share.
//!
//! **Many of them hold no text at all.** A photographed page is a JPEG in a
//! PDF wrapper, and the corpus is full of them -- somebody photographs a
//! printed dopis and shares it. There is no OCR here, so those come back empty
//! and [`crate::read`] drops the row's text rather than claiming the document
//! was blank.
//!
//! **The parser panics.** `pdf-extract` unwinds on malformed input rather than
//! returning an error, and an export folder is exactly where malformed input
//! lives: files truncated by a failed download, and files written by every
//! phone PDF app there is. One bad attachment must not take the run down, so
//! the call is wrapped. What a wrapped call cannot survive, running out of
//! stack or memory, is checked for first; see [`read`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

use pdf_extract::content::Content;
use pdf_extract::{Dictionary, Document, Object, ObjectId, PlainTextOutput, Stream};
use regex::bytes::Regex;

/// Stop caught PDF panics from printing.
///
/// `catch_unwind` stops the panic; it does not stop the *hook*, which runs
/// first and prints. `pdf-extract` panics with the whole offending font
/// dictionary as its message, so one run over the KRGM export put four
/// thousand-character `/CharProcs` dumps on stderr and buried the two lines
/// saying where the digest had been written.
///
/// The hook is filtered by the panic's own location rather than swapped in and
/// out around each call: taking and restoring it would be a race against the
/// window's other thread, and would silence a real panic that happened to land
/// in the gap. Filtering means everything that is not the PDF parser still
/// prints exactly as before.
///
/// Installed once, and never removed -- there is nothing to restore it to that
/// is more correct than this.
fn quiet_parser_panics() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let from_parser = info.location().is_some_and(|at| {
                let file = at.file();
                file.contains("pdf-extract") || file.contains("lopdf")
            });
            if !from_parser {
                previous(info);
            }
        }));
    });
}

pub fn extract(bytes: &[u8]) -> Option<String> {
    quiet_parser_panics();
    // `AssertUnwindSafe` because `bytes` is only ever read, here and by the
    // parser -- there is no half-mutated state for a caught panic to leave
    // behind.
    //
    // A panic is the same answer as a PDF the parser rejected: no text.
    catch_unwind(AssertUnwindSafe(|| read(bytes))).ok()?
}

/// The most a document's streams may unpack to, in bytes, pictures aside.
///
/// The `.docx` bound, for the same reason: [`crate::MAX_BYTES`] bounds the file
/// and not what is in it, and a deflate stream can hold a thousand times its
/// size.
const MAX_UNPACKED: u64 = 256 * 1024 * 1024;

/// The most page content the parser is given, in bytes, a form counted every
/// time it is drawn.
///
/// Lower than [`MAX_UNPACKED`], because content is parsed into a list of
/// operations many times its size. A page of a zapisnik is a few kilobytes.
const MAX_DRAWN: u64 = 64 * 1024 * 1024;

/// How deep forms may draw forms, and page trees may nest. Real ones go two or
/// three deep; a form that draws itself has no end.
const MAX_NESTING: usize = 32;

/// The text of a PDF, or `None` for one that is unreadable or unsafe to read.
///
/// **The parser follows a form wherever it leads.** `pdf-extract` calls itself
/// for every `Do`, with no limit, so a form that draws itself ran it off the
/// end of the stack, which no `catch_unwind` catches: the whole program went.
/// So what the document draws is walked here first, and the parser only ever
/// sees one that ends.
fn read(bytes: &[u8]) -> Option<String> {
    if !loads_within(bytes, MAX_UNPACKED) {
        return None;
    }
    let mut doc = Document::load_mem(bytes).ok()?;
    if doc.is_encrypted() {
        doc.decrypt("").ok()?;
    }

    let mut sizes = HashMap::new();
    let mut left = MAX_UNPACKED;
    for (id, object) in &mut doc.objects {
        let Object::Stream(stream) = object else {
            continue;
        };
        if is_image(stream) {
            // The parser unpacks a picture and reads it as page content. There
            // is no text in one.
            stream.set_plain_content(Vec::new());
            continue;
        }
        let size = unpacked(stream, left)?;
        left -= size;
        sizes.insert(*id, size);
    }

    let mut forms = Forms {
        doc: &doc,
        sizes,
        known: HashMap::new(),
    };
    let mut drawn = 0;
    for page in doc.get_pages().into_values() {
        drawn += forms.page(page)?;
        if drawn > MAX_DRAWN {
            return None;
        }
    }

    let mut text = String::new();
    pdf_extract::output_doc(&doc, &mut PlainTextOutput::new(&mut text)).ok()?;
    Some(text)
}

/// Whether the streams unpacked while the file is being loaded stay under
/// `limit`: the ones holding other objects, and the tables of where they are.
///
/// Measured in the raw bytes, because loading is what unpacks them.
///
/// shortcut: one that is encrypted, or spells its type with `#` escapes, is not
/// measured; read the dictionary properly if such a file ever turns up.
fn loads_within(bytes: &[u8], limit: u64) -> bool {
    static PATTERNS: OnceLock<[Regex; 3]> = OnceLock::new();
    let [kind, start, filter] = PATTERNS.get_or_init(|| {
        [
            r"(?-u)/(?:ObjStm|XRef)\b",
            r"(?-u)stream\r?\n",
            r"(?-u)/[A-Za-z0-9]+Decode\b",
        ]
        .map(|p| Regex::new(p).expect("a fixed pattern"))
    });
    let mut left = limit;
    for found in kind.find_iter(bytes) {
        let Some(data) = start.find_at(bytes, found.end()) else {
            break;
        };
        // Back to the start of this object, which is near.
        let near = found.start().saturating_sub(4096);
        let from = bytes[near..found.start()]
            .windows(3)
            .rposition(|w| w == b"obj")
            .map_or(near, |at| near + at);
        let filters: Vec<&[u8]> = filter
            .find_iter(&bytes[from..data.start()])
            .map(|m| m.as_bytes())
            .collect();
        let size = match filters[..] {
            [] => continue,
            [b"/FlateDecode"] => inflated(&bytes[data.end()..], left),
            // Nothing writes these packed any other way, or twice.
            _ => None,
        };
        match size {
            Some(size) => left -= size,
            None => return false,
        }
    }
    true
}

fn is_image(stream: &Stream) -> bool {
    let kind = stream.dict.get(b"Subtype").and_then(Object::as_name);
    kind.is_ok_and(|name| name == b"Image")
}

/// How many bytes `stream` unpacks to, or `None` past `limit`, without ever
/// holding more than that.
fn unpacked(stream: &Stream, limit: u64) -> Option<u64> {
    let filters = stream.filters().unwrap_or_default();
    let mut data = Cow::Borrowed(stream.content.as_slice());
    for filter in filters {
        // The most each can make of one byte. Deflate is measured instead: at
        // a thousand to one its worst case would refuse ordinary documents.
        let most = match filter {
            b"FlateDecode" => inflated(&data, limit)?,
            b"LZWDecode" => data.len() as u64 * 2731,
            b"ASCII85Decode" => data.len() as u64 * 4,
            // The parser cannot unpack it either, and reads it as it is.
            _ => break,
        };
        if most > limit {
            return None;
        }
        let mut dict = Dictionary::new();
        dict.set("Filter", Object::Name(filter.to_vec()));
        match Stream::new(dict, data.into_owned()).decompressed_content() {
            Ok(unpacked) => data = Cow::Owned(unpacked),
            // Broken: read as it is, like one the parser has no filter for.
            Err(_) => return Some(stream.content.len() as u64),
        }
    }
    let size = data.len() as u64;
    (size <= limit).then_some(size)
}

/// How many bytes of zlib `data` inflate to, or `None` past `limit`.
///
/// The `zip` crate is the inflater this crate has, and it reads an entry from a
/// stream, so the data is handed to it as one. The checksum is not known, and
/// failing it at the end changes nothing: everything has been counted by then.
fn inflated(data: &[u8], limit: u64) -> Option<u64> {
    // Two bytes of zlib header, then deflate.
    let Some(deflate) = data.get(2..) else {
        return Some(0);
    };
    let mut header = b"PK\x03\x04\x14\0\0\0\x08\0\0\0\0\0\0\0\0\0".to_vec();
    header.extend((deflate.len() as u32).to_le_bytes());
    header.extend([0; 8]);
    let mut input = header.chain(deflate);
    let mut entry = zip::read::read_zipfile_from_stream(&mut input).ok()??;
    let mut size = 0;
    let mut buf = [0; 64 * 1024];
    while let Ok(n @ 1..) = entry.read(&mut buf) {
        size += n as u64;
        if size > limit {
            return None;
        }
    }
    Some(size)
}

/// Works out what drawing each page costs, in bytes of content.
struct Forms<'a> {
    doc: &'a Document,
    /// What each stream unpacks to.
    sizes: HashMap<ObjectId, u64>,
    /// What each form costs and how deep it goes, under the resources it was
    /// drawn with: a form without its own uses its drawer's.
    known: HashMap<(ObjectId, *const Dictionary), (u64, usize)>,
}

impl<'a> Forms<'a> {
    fn page(&mut self, id: ObjectId) -> Option<u64> {
        // The parser climbs to the parent for whatever a page does not say, so
        // the climb has to end as well.
        let mut resources = None;
        let mut next = self.doc.get_dictionary(id).ok();
        for _ in 0..MAX_NESTING {
            let Some(node) = next else { break };
            resources = resources.or_else(|| self.dict(node, b"Resources"));
            next = node
                .get(b"Parent")
                .and_then(Object::as_reference)
                .and_then(|id| self.doc.get_dictionary(id))
                .ok();
        }
        if next.is_some() {
            return None;
        }
        // Added up before it is joined: a page may list one stream many times.
        let streams = self.doc.get_page_contents(id);
        let size = streams
            .iter()
            .filter_map(|id| self.sizes.get(id))
            .fold(0u64, |sum, n| sum.saturating_add(*n));
        if size > MAX_DRAWN {
            return None;
        }
        let Some(resources) = resources else {
            return Some(size);
        };
        let content = self.doc.get_page_content(id).ok()?;
        Some(size + self.drawn(&content, resources, 0)?.0)
    }

    fn dict(&self, of: &'a Dictionary, key: &[u8]) -> Option<&'a Dictionary> {
        let (_, object) = self.doc.dereference(of.get(key).ok()?).ok()?;
        object.as_dict().ok()
    }

    /// What `content` draws: how many bytes of forms, and how deep they go.
    /// `None` past [`MAX_DRAWN`] or [`MAX_NESTING`].
    fn drawn(
        &mut self,
        content: &[u8],
        resources: &'a Dictionary,
        depth: usize,
    ) -> Option<(u64, usize)> {
        let Some(named) = self.dict(resources, b"XObject") else {
            return Some((0, 0));
        };
        let mut forms: HashMap<&[u8], (ObjectId, &'a Stream)> = HashMap::new();
        for (name, object) in named.iter() {
            if let Ok((Some(id), Object::Stream(stream))) = self.doc.dereference(object) {
                if !is_image(stream) {
                    forms.insert(name, (id, stream));
                }
            }
        }
        if forms.is_empty() {
            return Some((0, 0));
        }
        let (mut total, mut deepest) = (0, 0);
        for step in Content::decode(content).ok()?.operations {
            let name = step.operands.first().map(Object::as_name);
            let (true, Some(Ok(name))) = (step.operator == "Do", name) else {
                continue;
            };
            if let Some((id, form)) = forms.get(name) {
                let (cost, height) = self.form(*id, form, resources, depth + 1)?;
                total += cost;
                deepest = deepest.max(height);
                if total > MAX_DRAWN {
                    return None;
                }
            }
        }
        Some((total, deepest))
    }

    fn form(
        &mut self,
        id: ObjectId,
        form: &'a Stream,
        drawer: &'a Dictionary,
        depth: usize,
    ) -> Option<(u64, usize)> {
        if depth > MAX_NESTING {
            return None;
        }
        let resources = self.dict(&form.dict, b"Resources").unwrap_or(drawer);
        let key = (id, resources as *const Dictionary);
        let (cost, height) = match self.known.get(&key) {
            Some(known) => *known,
            None => {
                let content = form
                    .decompressed_content()
                    .unwrap_or_else(|_| form.content.clone());
                let (inside, height) = self.drawn(&content, resources, depth)?;
                let cost = inside + self.sizes.get(&id).copied().unwrap_or(0);
                self.known.insert(key, (cost, height + 1));
                (cost, height + 1)
            }
        };
        // Known from a shallower place, it may still go too deep from here.
        (depth + height <= MAX_NESTING + 1).then_some((cost, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rubbish_is_none_rather_than_a_panic() {
        // A header and nothing else, which is what a download cut short by a
        // dropped connection leaves on disk.
        assert_eq!(extract(b"%PDF-1.4\n1 0 obj\n<< /Type /Cata"), None);
    }

    #[test]
    fn nothing_at_all_is_none() {
        assert_eq!(extract(b""), None);
    }

    /// A PDF of these objects, numbered from 1, with object 1 its catalogue.
    fn pdf(objects: &[String]) -> Vec<u8> {
        let mut out = String::from("%PDF-1.4\n");
        let mut table = String::new();
        for (n, body) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", out.len());
            out += &format!("{} 0 obj\n{body}\nendobj\n", n + 1);
        }
        let (size, at) = (objects.len() + 1, out.len());
        out += &format!("xref\n0 {size}\n0000000000 65535 f \n{table}");
        out += &format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF");
        out.into_bytes()
    }

    fn stream(dict: &str, content: &str) -> String {
        format!(
            "<< {dict} /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
    }

    /// One page that says "zapisnik" and draws `/F`, which is object 6; `rest`
    /// is the objects from there on.
    fn page(rest: &[String]) -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 600 800] >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources \
             << /Font << /T 5 0 R >> /XObject << /F 6 0 R >> >> >>"
                .to_string(),
            stream("", "BT /T 12 Tf 50 700 Td (zapisnik) Tj ET /F Do"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        objects.extend_from_slice(rest);
        pdf(&objects)
    }

    /// Object `n`, a form drawing the next one `times` over.
    fn form(n: usize, times: usize) -> String {
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9] \
                 /Resources << /XObject << /F {} 0 R >> >>",
                n + 1
            ),
            &"/F Do ".repeat(times),
        )
    }

    fn last_form() -> String {
        stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9]", "q Q")
    }

    #[test]
    fn a_form_that_draws_itself_is_refused_rather_than_followed() {
        // With its own resources, and with the page's, which also name it.
        let own = "/Subtype /Form /BBox [0 0 9 9] /Resources << /XObject << /F 6 0 R >> >>";
        for dict in [own, "/Subtype /Form /BBox [0 0 9 9]"] {
            assert_eq!(extract(&page(&[stream(dict, "/F Do")])), None);
        }
    }

    #[test]
    fn forms_are_read_as_deep_as_the_limit_and_no_deeper() {
        let nested = |deep: usize| {
            let mut rest: Vec<String> = (0..deep - 1).map(|i| form(6 + i, 1)).collect();
            rest.push(last_form());
            page(&rest)
        };
        // On the smallest stack this runs on: a Windows program's main thread.
        let deepest = nested(MAX_NESTING);
        let text = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || extract(&deepest))
            .unwrap()
            .join()
            .unwrap();
        assert!(text.expect("read").contains("zapisnik"));
        assert_eq!(extract(&nested(MAX_NESTING + 1)), None);
    }

    #[test]
    fn forms_that_double_at_every_step_are_refused() {
        // Thirty short forms, and a thousand million drawings of the last.
        let mut rest: Vec<String> = (0..29).map(|i| form(6 + i, 2)).collect();
        rest.push(last_form());
        assert_eq!(extract(&page(&rest)), None);
    }

    #[test]
    fn a_page_tree_that_is_its_own_parent_is_refused() {
        let text = String::from_utf8(page(&[last_form()])).unwrap();
        let looped = text.replace("/Count 1 ", "/Parent 2 0 R ");
        assert_eq!(extract(looped.as_bytes()), None);
    }

    #[test]
    fn a_picture_on_the_page_costs_nothing_and_hides_no_text() {
        let picture = stream("/Subtype /Image /Width 1 /Height 1", "/Nothing Do");
        let text = extract(&page(&[picture])).expect("read");
        assert!(text.contains("zapisnik"));
    }

    #[test]
    fn what_a_stream_unpacks_to_is_measured_up_to_a_limit() {
        let zeros = 1_000_000;
        let mut packed = Stream::new(Dictionary::new(), vec![b'0'; zeros]);
        packed.compress().unwrap();
        assert!(packed.content.len() < 10_000);
        assert_eq!(unpacked(&packed, 2_000_000), Some(zeros as u64));
        assert_eq!(unpacked(&packed, 999_999), None);

        // The same inside a file, where loading would unpack it.
        let mut file = b"7 0 obj << /Type /ObjStm /Filter /FlateDecode >> stream\r\n".to_vec();
        file.extend(&packed.content);
        file.extend(b"\nendstream endobj");
        assert!(loads_within(&file, 2_000_000));
        assert!(!loads_within(&file, 999_999));
    }
}
