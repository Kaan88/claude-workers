//! Reads form fields from a body already bounded by the HTTP listener. Filenames and other
//! part metadata are never used to name files on disk.

use memchr::memmem::Finder;

use crate::openai::Refusal;

const MALFORMED: Refusal = Refusal::InvalidImageRequest("body", "expected well-formed multipart/form-data");
const MAX_PARTS: usize = 64;

pub struct Fields<'a> {
    marker: Finder<'static>,
    remaining: Option<&'a [u8]>,
    parts: usize,
}

pub struct Field<'a> {
    pub name: &'a [u8],
    pub bytes: &'a [u8],
}

impl<'a> Fields<'a> {
    pub fn new(content_type: &str, body: &'a [u8]) -> Result<Self, Refusal> {
        let mime: mime::Mime = content_type.parse().map_err(|_| MALFORMED)?;
        let boundary = mime.get_param("boundary").filter(|_| mime.essence_str() == "multipart/form-data");
        let boundary = boundary.as_ref().map(mime::Name::as_str).ok_or(MALFORMED)?;
        if !(1..=70).contains(&boundary.len())
            || boundary.ends_with(' ')
            || !boundary.bytes().all(|b| b.is_ascii_alphanumeric() || b"'()+_,-./:=? ".contains(&b))
        {
            return Err(MALFORMED);
        }

        let marker = format!("\r\n--{boundary}");
        let finder = Finder::new(marker.as_bytes()).into_owned();
        let remaining = body
            .strip_prefix(&marker.as_bytes()[2..])
            .and_then(boundary_line)
            .or_else(|| delimiter(&finder, body).map(|(_, next)| next))
            .ok_or(MALFORMED)?;
        Ok(Self { marker: finder, remaining, parts: 0 })
    }

    pub fn next_field(&mut self) -> Result<Option<Field<'a>>, Refusal> {
        let Some(remaining) = self.remaining else { return Ok(None) };
        if self.parts >= MAX_PARTS {
            return Err(Refusal::InvalidImageRequest("body", "multipart image requests allow at most 64 parts"));
        }
        self.parts += 1;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let httparse::Status::Complete((offset, headers)) =
            httparse::parse_headers(&remaining[..remaining.len().min(16 * 1024)], &mut headers)
                .map_err(|_| MALFORMED)?
        else {
            return Err(MALFORMED);
        };
        let name = headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-disposition"))
            .and_then(|h| field_name(h.value))
            .ok_or(MALFORMED)?;
        let data = &remaining[offset..];
        let (end, next) = delimiter(&self.marker, data).ok_or(MALFORMED)?;
        self.remaining = next;
        Ok(Some(Field { name, bytes: &data[..end] }))
    }
}

/// A boundary opens another part (`Some`) or closes the form (`None`). Incomplete markers
/// inside a binary part are ignored. A closing boundary may be the last bytes of the body.
fn boundary_line(suffix: &[u8]) -> Option<Option<&[u8]>> {
    let closing = suffix.strip_prefix(b"--");
    let suffix = closing.unwrap_or(suffix);
    let padding = suffix.iter().take_while(|b| matches!(b, b' ' | b'\t')).count();
    let suffix = &suffix[padding..];
    match closing {
        Some(_) if suffix.is_empty() || suffix.starts_with(b"\r\n") => Some(None),
        Some(_) => None,
        None => suffix.strip_prefix(b"\r\n").map(Some),
    }
}

fn delimiter<'a>(marker: &Finder<'_>, body: &'a [u8]) -> Option<(usize, Option<&'a [u8]>)> {
    marker.find_iter(body).find_map(|at| boundary_line(&body[at + marker.needle().len()..]).map(|next| (at, next)))
}

/// The `name` parameter of `form-data`. Other parameters can appear in any order, including
/// quoted filenames with an escaped quote or semicolon.
fn field_name(disposition: &[u8]) -> Option<&[u8]> {
    let split = memchr::memchr(b';', disposition)?;
    if !disposition[..split].trim_ascii().eq_ignore_ascii_case(b"form-data") {
        return None;
    }
    let mut params = &disposition[split..];
    while let Some(rest) = params.trim_ascii_start().strip_prefix(b";") {
        let end = memchr::memchr2(b'=', b';', rest)?;
        if rest[end] != b'=' {
            return None;
        }
        let key = rest[..end].trim_ascii();
        let rest = rest[end + 1..].trim_ascii_start();
        let value;
        if let Some(quoted) = rest.strip_prefix(b"\"") {
            let mut escaped = false;
            let end = quoted.iter().position(|&b| {
                if std::mem::take(&mut escaped) {
                    return false;
                }
                escaped = b == b'\\';
                b == b'"'
            })?;
            value = &quoted[..end];
            params = &quoted[end + 1..];
        } else {
            let end = memchr::memchr(b';', rest).unwrap_or(rest.len());
            value = rest[..end].trim_ascii_end();
            params = &rest[end..];
        }
        if key.eq_ignore_ascii_case(b"name") && !value.is_empty() {
            return Some(value);
        }
    }
    None
}
