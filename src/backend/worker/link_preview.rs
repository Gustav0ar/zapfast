//! Read a page's title, description and picture from its HTML head, and
//! refuse hosts that point at the reader's own machine or network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::BaseMessage as _;
use crate::model::{ComposedPreview, LinkPreview};
use whatsapp_rust::download::{DownloadParams, MediaType};
use whatsapp_rust::prelude::wa;
use whatsapp_rust::waproto::protobuf::Message as _;

impl super::Worker {
    /// Recover preview metadata from retained protobufs without rederiving
    /// other message kinds or overwriting edited text and downloaded files.
    pub(super) fn backfill_link_previews(&mut self) {
        const KEY: &str = "link_preview_images_v1";
        if self.archive.meta(KEY).ok().flatten().as_deref() == Some("1") {
            return;
        }
        let mut complete = true;
        let mut after = 0;
        loop {
            let Ok(rows) = self.archive.link_previews_with_raw(after) else {
                return;
            };
            if rows.is_empty() {
                break;
            }
            if self.archive.begin_batch().is_err() {
                return;
            }
            for crate::archive::RawMessage {
                rowid,
                chat,
                id,
                raw,
            } in rows
            {
                after = rowid;
                let Some(raw) = raw else {
                    continue;
                };
                let Ok(raw) = wa::Message::decode_from_slice(&raw) else {
                    continue;
                };
                if !raw.base_message().extended_text_message.is_set() {
                    continue;
                }
                let Ok(Some(mut existing)) = self.archive.message(&chat, &id) else {
                    complete = false;
                    continue;
                };
                if existing.edited
                    || !matches!(existing.content, crate::model::Content::Text { .. })
                {
                    continue;
                }
                let Some(mut content) = super::classify(&raw) else {
                    continue;
                };
                if !matches!(
                    content,
                    crate::model::Content::Text {
                        preview: Some(_),
                        ..
                    }
                ) {
                    continue;
                }
                content.keep_local_paths(&existing.content);
                if let (
                    crate::model::Content::Text { preview: new, .. },
                    crate::model::Content::Text { preview, .. },
                ) = (&mut content, &mut existing.content)
                {
                    std::mem::swap(preview, new);
                }
                let thumbnail = existing
                    .thumbnail
                    .or_else(|| super::thumbnail_of(raw.base_message()));
                if self
                    .archive
                    .set_derived(
                        &chat,
                        &id,
                        &existing.content,
                        &existing.mentions,
                        thumbnail.as_deref(),
                        existing.forwarded,
                    )
                    .is_err()
                {
                    complete = false;
                }
            }
            if self.archive.end_batch().is_err() {
                return;
            }
        }
        if complete {
            let _ = self.archive.set_meta(KEY, "1");
        }
    }
}

/// Use the protocol library to download and verify WhatsApp's encrypted link
/// picture, including messages with no small inline JPEG at all.
pub(super) fn picture(text: &wa::message::ExtendedTextMessage) -> Option<DownloadParams> {
    let path = text
        .thumbnail_direct_path
        .as_deref()
        .filter(|path| !path.is_empty())?;
    DownloadParams::encrypted(
        path,
        text.media_key.as_deref()?,
        text.thumbnail_sha256.as_deref()?,
        text.thumbnail_enc_sha256.as_deref()?,
        0,
        MediaType::LinkThumbnail,
    )
    .ok()
}

/// A forwarded preview can retain the file after the source message is edited.
pub(super) fn cache_id(preview: &LinkPreview) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(preview.image_sha256.as_deref().unwrap_or_default());
    hash.update(preview.url.as_bytes());
    format!("preview-{}", crate::settings::hex(&hash.finalize()))
}

/// Matches WhatsApp's own link-preview crawler so sites like Facebook,
/// YouTube, TikTok, Reddit and Amazon serve Open Graph metadata instead of
/// login walls, bot challenges or oversized SPA shells.
const USER_AGENT: &str = "WhatsApp/2.25.12.75 A";
/// Page and picture together.
const TOTAL_TIME: Duration = Duration::from_secs(5);
/// The end of `TOTAL_TIME` kept for parsing the page, a head of at most
/// `MAX_PAGE` bytes, after reading stops.
const PARSE_TIME: Duration = Duration::from_millis(500);
/// Reading stops where the head ends; this bounds a page whose head does not.
/// Some heads are long: YouTube's tags start about 760 KiB in.
const MAX_PAGE: usize = 1024 * 1024;
const DEFAULT_PAGE_LIMIT: usize = 512 * 1024;
/// How long a YouTube link waits for oEmbed before reading the video page.
const OEMBED_TIME: Duration = Duration::from_secs(2);
const MAX_IMAGE: usize = 2 * 1024 * 1024;
pub(super) const PICTURE_LIMIT: u64 = MAX_IMAGE as u64;
pub(super) const PICTURE_LIMIT_ERROR: &str = "Link preview exceeds the 2 MiB download limit";
const MAX_REDIRECTS: usize = 8;
const THUMB_SIDE: u32 = 300;
const MIN_SIDE: u32 = 16;
/// The widest or tallest picture worth decoding, and the most memory its
/// decoder may ask for.
const MAX_SOURCE_SIDE: u32 = 8192;
const MAX_DECODE_BYTES: u64 = 64 * 1024 * 1024;
const JPEG_QUALITY: u8 = 70;
const TITLE_CHARS: usize = 300;
const DESCRIPTION_CHARS: usize = 600;

/// Bound decoded pixels before egui opens a downloaded preview. Reading the
/// header keeps full-quality pixels without decoding the image twice.
pub(super) fn valid_picture(path: &std::path::Path) -> bool {
    image::ImageReader::open(path)
        .ok()
        .and_then(|reader| reader.with_guessed_format().ok())
        .and_then(|reader| reader.into_dimensions().ok())
        .is_some_and(|(width, height)| {
            width > 0
                && height > 0
                && width <= MAX_SOURCE_SIDE
                && height <= MAX_SOURCE_SIDE
                // Allow for 16-bit RGBA sources as well as 8-bit JPEGs.
                && u64::from(width) * u64::from(height) * 8 <= MAX_DECODE_BYTES
        })
}

/// What a page says about itself, for the preview under an outgoing link.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PageMeta {
    pub title: Option<String>,
    pub description: Option<String>,
    pub video: bool,
    /// Already resolved against the page's address; always http or https.
    pub image: Option<String>,
}

/// Read the metadata from the part of `html` before `</head>` or `<body`.
/// Open Graph wins over Twitter cards, which win over the plain tags.
#[cfg(test)]
pub(super) fn parse_page(html: &str, base: &reqwest::Url) -> PageMeta {
    parse_document(html, base, false)
}

/// Read the metadata from an HTML or XHTML document before `</head>` or `<body`.
fn parse_document(html: &str, base: &reqwest::Url, xhtml: bool) -> PageMeta {
    // ASCII lowercasing keeps byte offsets, so searches on `lower` index `html`.
    let lower = html.to_ascii_lowercase();
    let end = html.len();

    let mut metas: Vec<(String, String)> = Vec::new();
    let mut title_tag = None;
    let mut at = 0;
    while let Some(found) = lower[at..end].find('<') {
        let start = at + found;
        at = start + 1;
        let rest = &lower[start..end];
        if rest.starts_with("<!--") {
            at = lower[start + 4..end]
                .find("-->")
                .map_or(end, |n| start + 4 + n + 3);
        } else if tag_is(rest, "<script")
            || tag_is(rest, "<style")
            || (xhtml && rest.starts_with("<![cdata["))
        {
            if rest.starts_with("<![cdata[") {
                at = lower[start + 9..]
                    .find("]]>")
                    .map_or(end, |n| start + 12 + n);
                continue;
            }
            let Some(open) = find_tag_end(rest) else {
                break;
            };
            let body = start + open + 1;
            let name = if tag_is(rest, "<script") {
                b"script".as_slice()
            } else {
                b"style"
            };
            at = if xhtml && is_self_closing_bytes(&rest.as_bytes()[..open]) {
                body
            } else {
                RawText::new(name, body)
                    .close(html.as_bytes(), xhtml)
                    .unwrap_or(end)
            };
        } else if tag_is(rest, "</head") || tag_is(rest, "<body") {
            break;
        } else if tag_is(rest, "<meta") {
            let (attrs, used) = attributes(&html[start + 5..end]);
            at = start + 5 + used;
            let mut key = None;
            let mut content = None;
            for (name, value) in attrs {
                match name.as_str() {
                    "property" | "name" if key.is_none() => key = Some(value),
                    "content" if content.is_none() => content = Some(value),
                    _ => {}
                }
            }
            if let (Some(key), Some(content)) = (key, content) {
                metas.push((key.trim().to_ascii_lowercase(), content));
            }
        } else if title_tag.is_none() && tag_is(rest, "<title") {
            let Some(open) = find_tag_end(rest) else {
                break;
            };
            let body = start + open + 1;
            // An unclosed title runs at most to the end of the head.
            let close = find_title_end(&lower, body, end);
            title_tag = Some(decode(&html[body..close]));
            at = close;
        } else if is_tag_start(rest.as_bytes()) {
            let Some(open) = find_tag_end(rest) else {
                break;
            };
            at = start + open + 1;
        }
    }

    let first = |keys: &[&str], limit: usize| {
        keys.iter().find_map(|wanted| {
            metas
                .iter()
                .filter(|(key, _)| key == wanted)
                .find_map(|(_, value)| clean(value, limit))
        })
    };
    let title = first(&["og:title", "twitter:title"], TITLE_CHARS)
        .or_else(|| title_tag.and_then(|text| clean(&text, TITLE_CHARS)));
    let description = first(
        &["og:description", "twitter:description", "description"],
        DESCRIPTION_CHARS,
    );
    let image = [
        "og:image",
        "og:image:secure_url",
        "og:image:url",
        "twitter:image",
        "twitter:image:src",
    ]
    .iter()
    .find_map(|wanted| {
        metas
            .iter()
            .filter(|(key, _)| key == wanted)
            .find_map(|(_, value)| resolve(value, base))
    });
    PageMeta {
        title,
        description,
        video: first(&["og:type"], 80)
            .is_some_and(|kind| kind == "video" || kind.starts_with("video.")),
        image,
    }
}

/// Match a tag name in a lowercase HTML slice up to a tag name boundary.
fn tag_is(rest: &str, name: &str) -> bool {
    rest.starts_with(name)
        && rest
            .as_bytes()
            .get(name.len())
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
}

/// Tracks HTML tag-name and attribute-value boundaries so quotes only open at
/// the start of an attribute value and `>` inside quoted values is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagAttrState {
    TagName,
    BeforeName,
    Name,
    BeforeValue,
    Unquoted,
    Quoted(u8),
}

impl TagAttrState {
    /// Scans `bytes` for the closing `>`, updating `self` and `last_non_ws` so
    /// incremental callers can resume across network chunks.
    fn advance(&mut self, bytes: &[u8], last_non_ws: &mut u8) -> Option<usize> {
        let mut i = 0;
        while i < bytes.len() {
            if let Self::Quoted(quote) = *self {
                let offset = bytes[i..].iter().position(|&b| b == quote)?;
                i += offset + 1;
                *self = Self::BeforeName;
                *last_non_ws = quote;
                continue;
            }
            let byte = bytes[i];
            if byte == b'>' {
                return Some(i);
            }
            if !byte.is_ascii_whitespace() {
                *last_non_ws = byte;
            }
            *self = match *self {
                Self::TagName => {
                    if byte.is_ascii_whitespace() || byte == b'/' {
                        Self::BeforeName
                    } else {
                        Self::TagName
                    }
                }
                Self::BeforeName => {
                    if byte.is_ascii_whitespace() || byte == b'/' {
                        Self::BeforeName
                    } else {
                        Self::Name
                    }
                }
                Self::Name => match byte {
                    b'=' => Self::BeforeValue,
                    b'/' => Self::BeforeName,
                    _ => Self::Name,
                },
                Self::BeforeValue => {
                    if byte.is_ascii_whitespace() {
                        Self::BeforeValue
                    } else if matches!(byte, b'"' | b'\'') {
                        Self::Quoted(byte)
                    } else {
                        Self::Unquoted
                    }
                }
                Self::Unquoted => {
                    if byte.is_ascii_whitespace() {
                        Self::BeforeName
                    } else {
                        Self::Unquoted
                    }
                }
                Self::Quoted(_) => unreachable!(),
            };
            i += 1;
        }
        None
    }
}

fn is_tag_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == b'>' || byte == b'/'
}

/// Whether `bytes` starts an HTML opening or closing tag (`<a...` or `</a...`).
fn is_tag_start(bytes: &[u8]) -> bool {
    if bytes.first() != Some(&b'<') {
        return false;
    }
    match bytes.get(1) {
        Some(&b) if b.is_ascii_alphabetic() => true,
        Some(&b'/') => bytes.get(2).is_some_and(u8::is_ascii_alphabetic),
        _ => false,
    }
}

/// Finds the closing `>` of a tag starting at `<`, ignoring `>` inside quoted
/// attribute values while treating quotes inside unquoted values literally.
fn find_tag_end(tag: &str) -> Option<usize> {
    let bytes = tag.as_bytes();
    let start = if bytes.starts_with(b"</") {
        2
    } else if bytes.starts_with(b"<") {
        1
    } else {
        0
    };
    let mut state = TagAttrState::TagName;
    let mut last_non_ws = 0;
    let offset = state.advance(&bytes[start..], &mut last_non_ws)?;
    Some(start + offset)
}

/// A literal head marker is text in a closed title. For a broken
/// title use the head boundary as the fallback.
fn find_title_end(lower: &str, body: usize, end: usize) -> usize {
    if let Some(close) = RawText::new(b"title", body).close(lower.as_bytes(), false) {
        return close;
    }
    let mut at = body;
    while let Some(found) = lower[at..end].find('<') {
        let start = at + found;
        let rest = &lower[start..end];
        if tag_is(rest, "</title") || tag_is(rest, "</head") || tag_is(rest, "<body") {
            return start;
        }
        at = start + 1;
    }
    end
}

/// The attributes of a tag whose name has been read, with lowercase names and
/// decoded values.
fn attributes(input: &str) -> (Vec<(String, String)>, usize) {
    let bytes = input.as_bytes();
    let skip_space = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'>' => return (out, i + 1),
            c if c.is_ascii_whitespace() || c == b'/' => i += 1,
            _ => {
                let start = i;
                // A name always takes its first byte, even a stray '='.
                i += 1;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'=' | b'>' | b'/')
                {
                    i += 1;
                }
                let name = input[start..i].to_ascii_lowercase();
                i = skip_space(i);
                if bytes.get(i) != Some(&b'=') {
                    continue;
                }
                i = skip_space(i + 1);
                let value = match bytes.get(i) {
                    Some(&quote @ (b'"' | b'\'')) => {
                        let from = i + 1;
                        let to = input[from..]
                            .find(quote as char)
                            .map_or(bytes.len(), |n| from + n);
                        i = (to + 1).min(bytes.len());
                        &input[from..to]
                    }
                    _ => {
                        let from = i;
                        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>'
                        {
                            i += 1;
                        }
                        let value = &input[from..i];
                        // A self-closing slash ends the tag, not the value.
                        if bytes.get(i) == Some(&b'>') {
                            value.strip_suffix('/').unwrap_or(value)
                        } else {
                            value
                        }
                    }
                };
                out.push((name, decode(value)));
            }
        }
    }
    (out, bytes.len())
}

/// Collapse whitespace and cap at `limit` characters; `None` if nothing is left.
fn clean(text: &str, limit: usize) -> Option<String> {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // `take` cuts on a character boundary.
    let capped: String = words.chars().take(limit).collect();
    let capped = capped.trim_end().to_owned();
    (!capped.is_empty()).then_some(capped)
}

/// Replace the named entities pages use and numeric references.
fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        // Only the next 11 bytes can hold the `;`, so a page full of `&`
        // costs a constant each, not a scan of the rest.
        let decoded = rest.as_bytes()[1..]
            .iter()
            .take(11)
            .position(|&byte| byte == b';')
            .and_then(|n| entity(rest.get(1..1 + n)?).map(|c| (c, n + 2)));
        match decoded {
            Some((c, used)) => {
                // `&#0;` and the like would put control characters in a title.
                if !c.is_control() {
                    out.push(c);
                }
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        "ndash" => Some('\u{2013}'),
        "mdash" => Some('\u{2014}'),
        "hellip" => Some('\u{2026}'),
        "lsquo" => Some('\u{2018}'),
        "rsquo" => Some('\u{2019}'),
        "ldquo" => Some('\u{201c}'),
        "rdquo" => Some('\u{201d}'),
        "laquo" => Some('\u{ab}'),
        "raquo" => Some('\u{bb}'),
        "middot" => Some('\u{b7}'),
        "bull" => Some('\u{2022}'),
        "copy" => Some('\u{a9}'),
        "reg" => Some('\u{ae}'),
        "trade" => Some('\u{2122}'),
        "euro" => Some('\u{20ac}'),
        "pound" => Some('\u{a3}'),
        "yen" => Some('\u{a5}'),
        "deg" => Some('\u{b0}'),
        "times" => Some('\u{d7}'),
        "eacute" => Some('\u{e9}'),
        "egrave" => Some('\u{e8}'),
        "aacute" => Some('\u{e1}'),
        "agrave" => Some('\u{e0}'),
        "uuml" => Some('\u{fc}'),
        "ouml" => Some('\u{f6}'),
        "auml" => Some('\u{e4}'),
        "Uuml" => Some('\u{dc}'),
        "Ouml" => Some('\u{d6}'),
        "Auml" => Some('\u{c4}'),
        "szlig" => Some('\u{df}'),
        "ccedil" => Some('\u{e7}'),
        "ntilde" => Some('\u{f1}'),
        _ => {
            let digits = name.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// The picture's address against the page's, if it is a web address.
fn resolve(value: &str, base: &reqwest::Url) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let url = base.join(value).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.into())
}

/// Whether `ip` is the machine itself or a private, link-local or shared
/// address, which a preview fetch must never reach.
pub(super) fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => local_v4(ip),
        IpAddr::V6(ip) => local_v6(ip),
    }
}

fn local_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        // 0.0.0.0/8, "this network", which includes the unspecified address.
        || a == 0
        // 240.0.0.0/4 reserved, which includes the broadcast address.
        || a >= 240
        // 100.64.0.0/10, carrier-grade NAT.
        || (a == 100 && b & 0xc0 == 64)
        // 192.0.0.0/24, protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15, benchmarking.
        || (a == 198 && b & 0xfe == 18)
}

fn local_v6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let first = seg[0];
    let embedded = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        local_v4(Ipv4Addr::new(a, b, c, d))
    };
    ip.is_loopback()
        || ip.is_unspecified()
        // fc00::/7 unique-local, fe80::/10 link-local and fec0::/10 site-local.
        || first & 0xfe00 == 0xfc00
        || first & 0xffc0 == 0xfe80
        || first & 0xffc0 == 0xfec0
        // ff00::/8 multicast.
        || first & 0xff00 == 0xff00
        || ip.to_ipv4_mapped().is_some_and(local_v4)
        // ::a.b.c.d, the deprecated IPv4-compatible form.
        || seg[..6] == [0; 6]
        // 64:ff9b::/96 (NAT64) and 2002::/16 (6to4) reach their embedded address.
        || (seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && embedded(seg[6], seg[7]))
        || (first == 0x2002 && embedded(seg[1], seg[2]))
}

/// `localhost`, `*.localhost` and `*.local` (mDNS), in any case, with or
/// without the root dot.
pub(super) fn is_local_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local")
}

/// Whether a link may be fetched going by its text alone: a web address whose
/// host is not a local name or a local address. Names that resolve to local
/// addresses are the fetcher's to catch.
pub(super) fn literal_host_allowed(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    // IPv6 literals come bracketed.
    match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => !is_local_ip(ip),
        Err(_) => !is_local_name(host),
    }
}

/// Shrink a picture to at most 300 px on its long side and encode it as JPEG.
/// Pictures too small to be worth showing, and anything undecodable, give `None`.
pub(super) fn thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    // A small file can claim a huge picture: the header's size is checked
    // against the limits when the decoder is made, before any pixel is read.
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    if image.width() < MIN_SIDE || image.height() < MIN_SIDE {
        return None;
    }
    // `thumbnail` would also enlarge a small picture.
    let image = if image.width() > THUMB_SIDE || image.height() > THUMB_SIDE {
        image.thumbnail(THUMB_SIDE, THUMB_SIDE)
    } else {
        image
    };
    // Transparent areas would turn black as plain RGB: lay them on white.
    let mut rgb = image::RgbImage::new(image.width(), image.height());
    for (x, y, pixel) in image.to_rgba8().enumerate_pixels() {
        let [r, g, b, a] = pixel.0;
        let over = |c: u8| ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8;
        rgb.put_pixel(x, y, image::Rgb([over(r), over(g), over(b)]));
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    Some(out)
}

/// Resolves names itself so that a name pointing at the reader's own network
/// is refused, and the connection goes to the addresses that were checked.
struct GuardedResolver;

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if found.is_empty() || found.iter().any(|addr| is_local_ip(addr.ip())) {
                return Err("the address is not public".into());
            }
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The page up to where its head ends, which is all `parse_page` reads, or
/// `limit` bytes. A head cut short, by the cap, at `deadline` or by a failed
/// read, keeps only its whole tags, so a page that stalls or breaks off still
/// gives what its head named. A page that simply ends loses only a tag it left
/// unfinished, so the text of a title it never closed stays.
async fn read_head(
    mut response: reqwest::Response,
    deadline: tokio::time::Instant,
    limit: usize,
    xhtml: bool,
) -> Vec<u8> {
    let mut body = Vec::new();
    let mut scan = HeadScanner::new(xhtml);
    let mut utf16 = None;
    let mut eof = false;
    while body.len() < limit {
        let chunk = match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => {
                eof = true;
                break;
            }
            _ => break,
        };
        body.extend_from_slice(&chunk[..chunk.len().min(limit - body.len())]);
        if xhtml && scan.cursor == 0 {
            if body.len() < 2 {
                continue;
            }
            utf16 = match &body[..2] {
                [0xff, 0xfe] | [b'<', 0] => Some(true),
                [0xfe, 0xff] | [0, b'<'] => Some(false),
                _ => None,
            };
        }
        if utf16.is_none() && scan.advance(&body) {
            body.truncate(scan.start);
            return body;
        }
    }
    if let Some(le) = utf16 {
        let units = body.as_chunks::<2>().0.iter().map(|c| {
            if le {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        });
        body = char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect::<String>()
            .into_bytes();
        if scan.advance(&body) {
            body.truncate(scan.start);
            return body;
        }
    }
    if !eof {
        body.truncate(scan.whole);
    } else if matches!(scan.state, HeadScanState::Tag { .. }) {
        body.truncate(scan.start);
    }
    body
}

#[cfg(test)]
fn whole_tags_end(head: &[u8]) -> usize {
    let mut scan = HeadScanner::new(false);
    scan.advance(head);
    scan.whole
}

/// Preserve the cursor across network chunks, including split closing tags
/// and CDATA containing what looks like the end of a script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawText {
    name: &'static [u8],
    at: usize,
    cdata: bool,
}
impl RawText {
    fn new(name: &'static [u8], at: usize) -> Self {
        Self {
            name,
            at,
            cdata: false,
        }
    }
    fn close(&mut self, buf: &[u8], xhtml: bool) -> Option<usize> {
        while self.at < buf.len() {
            let rest = &buf[self.at..];
            if self.cdata {
                let Some(n) = find_ascii_ci(rest, b"]]>") else {
                    self.at += rest.len().saturating_sub(2);
                    return None;
                };
                self.at += n + 3;
                self.cdata = false;
                continue;
            }
            let Some(n) = rest.iter().position(|&c| c == b'<') else {
                self.at = buf.len();
                return None;
            };
            self.at += n;
            let tag = &buf[self.at..];
            let len = self.name.len() + 2;
            if tag.len() <= len || (xhtml && tag.len() < 9 && b"<![CDATA[".starts_with(tag)) {
                return None;
            }
            if xhtml && tag.starts_with(b"<![CDATA[") {
                self.at += 9;
                self.cdata = true;
                continue;
            }
            if tag.starts_with(b"</")
                && tag[2..len].eq_ignore_ascii_case(self.name)
                && is_tag_boundary(tag[len])
            {
                return Some(self.at);
            }
            self.at += 1;
        }
        None
    }
}

/// The body up to `limit` bytes, and whether more followed.
async fn read_body(mut response: reqwest::Response, limit: usize) -> Option<(Vec<u8>, bool)> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > limit {
            body.truncate(limit);
            return Some((body, true));
        }
    }
    Some((body, false))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagKind {
    HeadOrBody,
    Raw(&'static [u8]),
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadScanState {
    Normal,
    Comment,
    Raw(RawText),
    Tag {
        kind: TagKind,
        attr: TagAttrState,
        last_non_ws: u8,
    },
}

/// Incrementally scans raw HTML/XHTML bytes across network chunks in linear
/// time to detect a real `</head>` or `<body>` boundary outside comments,
/// scripts, styles and quoted tag attributes.
struct HeadScanner {
    start: usize,
    whole: usize,
    state: HeadScanState,
    cursor: usize,
    xhtml: bool,
}

impl HeadScanner {
    fn new(xhtml: bool) -> Self {
        Self {
            start: 0,
            whole: 0,
            state: HeadScanState::Normal,
            cursor: 0,
            xhtml,
        }
    }

    /// Scans newly appended bytes in `buf` and returns `true` once a real
    /// `</head>` or `<body>` tag is reached.
    fn advance(&mut self, buf: &[u8]) -> bool {
        loop {
            match self.state {
                HeadScanState::Comment => {
                    if let Some(pos) = find_ascii_ci(&buf[self.cursor..], b"-->") {
                        self.cursor += pos + 3;
                        self.state = HeadScanState::Normal;
                    } else {
                        self.cursor = buf.len().saturating_sub(2).max(self.cursor);
                        return false;
                    }
                }
                HeadScanState::Raw(mut text) => {
                    let Some(end) = text.close(buf, self.xhtml) else {
                        self.state = HeadScanState::Raw(text);
                        return false;
                    };
                    self.cursor = end;
                    self.state = HeadScanState::Normal;
                }
                HeadScanState::Tag {
                    kind,
                    mut attr,
                    mut last_non_ws,
                } => {
                    let Some(offset) = attr.advance(&buf[self.cursor..], &mut last_non_ws) else {
                        self.cursor = buf.len();
                        self.state = HeadScanState::Tag {
                            kind,
                            attr,
                            last_non_ws,
                        };
                        return false;
                    };
                    self.cursor += offset + 1;
                    self.whole = self.cursor;
                    match kind {
                        TagKind::HeadOrBody => return true,
                        TagKind::Raw(name) => {
                            self.state = if self.xhtml && last_non_ws == b'/' {
                                HeadScanState::Normal
                            } else {
                                HeadScanState::Raw(RawText::new(name, self.cursor))
                            };
                        }
                        TagKind::Other => self.state = HeadScanState::Normal,
                    }
                }
                HeadScanState::Normal => {
                    let Some(offset) = buf[self.cursor..].iter().position(|&b| b == b'<') else {
                        self.cursor = buf.len();
                        return false;
                    };
                    let start = self.cursor + offset;
                    self.start = start;
                    let rest = &buf[start..];
                    if rest.len() < 2 {
                        self.cursor = start;
                        return false;
                    }
                    if rest[1] == b'!' {
                        if rest.len() < 4 {
                            self.cursor = start;
                            return false;
                        }
                        if rest.starts_with(b"<!--") {
                            self.cursor = start + 4;
                            self.state = HeadScanState::Comment;
                        } else {
                            self.cursor = start + 2;
                        }
                        continue;
                    }
                    let name_start = if rest[1] == b'/' {
                        if rest.len() < 3 {
                            self.cursor = start;
                            return false;
                        }
                        if !rest[2].is_ascii_alphabetic() {
                            self.cursor = start + 2;
                            continue;
                        }
                        2
                    } else if rest[1].is_ascii_alphabetic() {
                        1
                    } else {
                        self.cursor = start + 1;
                        continue;
                    };
                    // Only the first 7 letters can distinguish `</head`, `<body`,
                    // `<script`, or `<style`; longer names move into tag scanning
                    // immediately so split chunks stay linear.
                    let max_end = rest.len().min(name_start + 7);
                    let mut name_end = name_start;
                    while name_end < max_end && rest[name_end].is_ascii_alphabetic() {
                        name_end += 1;
                    }
                    if name_end == rest.len() && name_end < name_start + 7 {
                        self.cursor = start;
                        return false;
                    }
                    let boundary = rest.get(name_end).is_some_and(|&b| is_tag_boundary(b));
                    let name = &rest[..name_end];
                    let (kind, attr) = if !boundary {
                        (TagKind::Other, TagAttrState::TagName)
                    } else if name.eq_ignore_ascii_case(b"</head")
                        || name.eq_ignore_ascii_case(b"<body")
                    {
                        (TagKind::HeadOrBody, TagAttrState::BeforeName)
                    } else if name.eq_ignore_ascii_case(b"<script") {
                        (TagKind::Raw(b"script"), TagAttrState::BeforeName)
                    } else if name.eq_ignore_ascii_case(b"<style") {
                        (TagKind::Raw(b"style"), TagAttrState::BeforeName)
                    } else if name.eq_ignore_ascii_case(b"<title") {
                        (TagKind::Raw(b"title"), TagAttrState::BeforeName)
                    } else {
                        (TagKind::Other, TagAttrState::BeforeName)
                    };
                    self.cursor = start + name_end;
                    self.state = HeadScanState::Tag {
                        kind,
                        attr,
                        last_non_ws: 0,
                    };
                }
            }
        }
    }
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn is_self_closing_bytes(open_tag: &[u8]) -> bool {
    open_tag
        .iter()
        .rev()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|&b| b == b'/')
}

/// Makes SOCKS proxies resolve the target name themselves, so it is never
/// looked up on this computer. Credentials and other schemes are unchanged.
fn proxy_url_for_preview(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("socks5://") {
        format!("socks5h://{rest}")
    } else if let Some(rest) = url.strip_prefix("socks4://") {
        format!("socks4a://{rest}")
    } else {
        url.to_owned()
    }
}

/// One account's preview client, kept so later previews reuse its
/// connections, and rebuilt when the proxy changes.
#[derive(Clone, Default)]
pub(super) struct Clients(Arc<Mutex<Option<ProxiedClient>>>);

/// A client and the proxy it was built for.
type ProxiedClient = (Option<String>, reqwest::Client);

fn client(clients: &Clients, url: &reqwest::Url) -> Option<reqwest::Client> {
    crate::proxy::https_ready();
    let proxy = crate::proxy::from_settings()
        .ok()?
        .or_else(|| url.host_str().and_then(crate::proxy::from_env))
        .map(|proxy| proxy_url_for_preview(proxy.url()));
    let mut cached = clients.0.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((key, client)) = cached.as_ref()
        && *key == proxy
    {
        return Some(client.clone());
    }
    let client = build_client(proxy.as_deref())?;
    *cached = Some((proxy, client.clone()));
    Some(client)
}

fn build_client(proxy: Option<&str>) -> Option<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_REDIRECTS || !literal_host_allowed(attempt.url()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .no_proxy();
    let builder = match proxy {
        Some(proxy) => builder.proxy(reqwest::Proxy::all(proxy).ok()?),
        None => builder.dns_resolver(Arc::new(GuardedResolver)),
    };
    builder.build().ok()
}

/// The video a YouTube link plays.
fn youtube_id(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?;
    let host = ["www.", "m.", "music."]
        .iter()
        .find_map(|prefix| host.strip_prefix(prefix))
        .unwrap_or(host);
    let mut segments = url.path_segments()?;
    let id = match host {
        "youtu.be" => segments.next()?.to_owned(),
        "youtube.com" | "youtube-nocookie.com" => match segments.next()? {
            "watch" => url
                .query_pairs()
                .find(|(key, _)| key == "v")?
                .1
                .into_owned(),
            "shorts" | "live" | "embed" | "v" => segments.next()?.to_owned(),
            _ => return None,
        },
        _ => return None,
    };
    (id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some(id)
}

#[derive(serde::Deserialize)]
struct OEmbed {
    title: Option<String>,
    author_name: Option<String>,
}

/// A YouTube video's title, channel and thumbnail, read from YouTube's small
/// oEmbed answer and its thumbnail together instead of the watch page.
async fn fetch_youtube(
    client: &reqwest::Client,
    requested: &str,
    id: &str,
    deadline: tokio::time::Instant,
) -> Option<ComposedPreview> {
    let mut oembed = reqwest::Url::parse("https://www.youtube.com/oembed").ok()?;
    oembed
        .query_pairs_mut()
        .append_pair("url", &format!("https://www.youtube.com/watch?v={id}"))
        .append_pair("format", "json");
    let info = tokio::time::timeout(OEMBED_TIME, async {
        let response = client.get(oembed).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let (bytes, truncated) = read_body(response, 64 * 1024).await?;
        if truncated {
            return None;
        }
        serde_json::from_slice::<OEmbed>(&bytes).ok()
    });
    let picture = format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg");
    let thumbnail = fetch_image(client, &picture);
    tokio::pin!(info, thumbnail);
    let mut early_thumbnail = None;
    let info = loop {
        tokio::select! {
            info = &mut info => break info.ok().flatten(),
            fetched = &mut thumbnail, if early_thumbnail.is_none() => {
                early_thumbnail = Some(fetched);
            }
        }
    };
    // Returning here drops the thumbnail request, so the page fallback keeps
    // its share of the time.
    let info = info?;
    let title = info
        .title
        .as_deref()
        .and_then(|title| clean(title, TITLE_CHARS))?;
    let thumbnail = match early_thumbnail {
        Some(thumbnail) => thumbnail,
        None => tokio::time::timeout_at(deadline, thumbnail)
            .await
            .ok()
            .flatten(),
    };
    Some(ComposedPreview {
        preview: LinkPreview {
            url: requested.to_owned(),
            video: true,
            image: None,
            image_sha256: None,
            title: Some(title),
            description: info
                .author_name
                .as_deref()
                .and_then(|author| clean(author, DESCRIPTION_CHARS)),
        },
        thumbnail,
    })
}

/// Read the page at `url` and, if it describes itself, its picture. Only the
/// linked site is contacted, and for a YouTube video YouTube's oEmbed answer
/// and thumbnail host. Gives `None` on any failure or when the page says
/// nothing; nothing about the link is logged.
pub(super) async fn fetch(url: String, clients: Clients) -> Option<ComposedPreview> {
    fetch_inner(url, &clients).await
}

async fn fetch_inner(url: String, clients: &Clients) -> Option<ComposedPreview> {
    let deadline = tokio::time::Instant::now() + TOTAL_TIME;
    // The preview names the address that was asked for, not where it led.
    let requested = crate::safety::preview_url(&url)?;
    let parsed = reqwest::Url::parse(&requested).ok()?;
    if !literal_host_allowed(&parsed) {
        return None;
    }
    let client = client(clients, &parsed)?;
    if let Some(id) = youtube_id(&parsed)
        && let Some(preview) = fetch_youtube(&client, &requested, &id, deadline).await
    {
        return Some(preview);
    }
    preview_from(&client, requested, parsed, deadline).await
}

/// The preview from an address that passed the checks above. Tests run it
/// against a page on this machine, which `fetch_inner` would refuse.
async fn preview_from(
    client: &reqwest::Client,
    requested: String,
    parsed: reqwest::Url,
    deadline: tokio::time::Instant,
) -> Option<ComposedPreview> {
    // Reading stops early enough to leave parsing its time before `deadline`,
    // so a head cut short by the time still gives its title.
    let read_by = deadline.checked_sub(PARSE_TIME).unwrap_or(deadline);
    let response = tokio::time::timeout_at(
        read_by,
        client
            .get(parsed)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()?
        .trim();
    let xhtml = mime.eq_ignore_ascii_case("application/xhtml+xml");
    if !xhtml && !mime.eq_ignore_ascii_case("text/html") {
        return None;
    }
    let meta = read_page(response, read_by, deadline, xhtml).await?;
    if meta.title.is_none() && meta.description.is_none() && meta.image.is_none() {
        return None;
    }

    // A head that took all the time leaves none for its picture.
    let thumbnail = match meta.image.as_deref() {
        Some(image) if tokio::time::Instant::now() < deadline => {
            tokio::time::timeout_at(deadline, fetch_image(client, image))
                .await
                .ok()
                .flatten()
        }
        _ => None,
    };
    Some(ComposedPreview {
        preview: LinkPreview {
            image_sha256: None,
            video: meta.video,
            image: None,
            url: requested,
            title: meta.title,
            description: meta.description,
        },
        thumbnail,
    })
}

async fn read_page(
    response: reqwest::Response,
    read_by: tokio::time::Instant,
    deadline: tokio::time::Instant,
    xhtml: bool,
) -> Option<PageMeta> {
    // YouTube can put Open Graph tags 850 KiB into the head. Use the final
    // host after redirects, including those from youtu.be.
    let base = response.url().clone();
    let limit = match base.host_str() {
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be") => MAX_PAGE,
        _ => DEFAULT_PAGE_LIMIT,
    };
    let bytes = read_head(response, read_by, limit, xhtml).await;
    // Parsing a large page is CPU work no timeout or abort can interrupt.
    let parse = tokio::task::spawn_blocking(move || {
        parse_document(&String::from_utf8_lossy(&bytes), &base, xhtml)
    });
    tokio::time::timeout_at(deadline, parse).await.ok()?.ok()
}

async fn fetch_image(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let url = reqwest::Url::parse(url).ok()?;
    // A literal address skips the resolver, so check it here.
    if !literal_host_allowed(&url) {
        return None;
    }
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "image/*,*/*;q=0.8")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let (bytes, truncated) = read_body(response, MAX_IMAGE).await?;
    if truncated {
        return None;
    }
    tokio::task::spawn_blocking(move || thumbnail(&bytes))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn link_preview_download_uses_link_thumbnail_keys_and_hashes() {
        use whatsapp_rust::wacore::download::Downloadable;
        let mut text = wa::message::ExtendedTextMessage::default();
        text.thumbnail_direct_path = Some("/v/t62/synthetic".into());
        text.media_key = Some(vec![1; 32]);
        text.thumbnail_sha256 = Some(vec![2; 32]);
        text.thumbnail_enc_sha256 = Some(vec![3; 32]);
        let full = picture(&text).expect("valid encrypted picture");
        assert_eq!(full.app_info(), MediaType::LinkThumbnail);
        assert_eq!(full.direct_path(), text.thumbnail_direct_path.as_deref());
        assert_eq!(full.media_key(), text.media_key.as_deref());
        assert_eq!(full.file_sha256(), text.thumbnail_sha256.as_deref());
        assert_eq!(full.file_enc_sha256(), text.thumbnail_enc_sha256.as_deref());
        text.media_key = Some(vec![1; 31]);
        assert!(
            picture(&text).is_none(),
            "invalid keys never reach the downloader"
        );
    }

    #[test]
    fn link_preview_recognizes_open_graph_video_metadata() {
        let url = reqwest::Url::parse("https://example.com/clip").unwrap();
        let meta = parse_page("<meta property='og:type' content='video.other'>", &url);
        assert!(meta.video);
        let article = parse_page("<meta property='og:type' content='article'>", &url);
        assert!(!article.video);
    }

    /// Every `&` here looks for a `;` that never comes; the look is bounded,
    /// so the page decodes in linear time.
    #[test]
    fn decode_of_a_page_of_ampersands_is_linear() {
        let text = "&".repeat(512 * 1024);
        assert_eq!(decode(&text), text);
        let wide = "&é".repeat(1024);
        assert_eq!(decode(&wide), wide);
    }

    #[test]
    fn the_head_end_is_found_across_chunks() {
        fn head_end_after(bytes: &[u8], split: usize) -> Option<usize> {
            let mut scan = HeadScanner::new(false);
            assert!(!scan.advance(&bytes[..split]));
            scan.advance(bytes).then_some(scan.start)
        }
        let first = b"<head><title>t</title></HE".to_vec();
        assert_eq!(head_end_after(&first, 0), None);
        let mut both = first.clone();
        both.extend_from_slice(b"AD><p>");
        assert_eq!(head_end_after(&both, first.len()), Some(22));
        assert_eq!(head_end_after(b"<head></head>", 0), Some(6));
        assert_eq!(head_end_after(b"<title>t</title><BODY>", 0), Some(16));
        assert_eq!(
            head_end_after(b"<head><meta name=\"a\" content=\"b\">", 0),
            None
        );
    }

    /// A page served on this machine: `sent`, under a length of `length`
    /// bytes. A length past `sent` leaves the page stalled after it.
    async fn local_page(sent: String, length: usize) -> reqwest::Url {
        serve(sent, length, false).await
    }

    /// `local_page`, but the connection closes after `sent`, short of `length`.
    async fn broken_page(sent: String, length: usize) -> reqwest::Url {
        serve(sent, length, true).await
    }

    async fn serve(sent: String, length: usize, close: bool) -> reqwest::Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Read the whole request first: closing on an unread one resets the
            // connection before the client has its answer.
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|found| found == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {length}\r\n\r\n"
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            // The reader may stop before the end; that is not this server's failure.
            let _ = socket.write_all(sent.as_bytes()).await;
            if !close {
                std::future::pending::<()>().await;
            }
        });
        reqwest::Url::parse(&format!("http://{address}/")).unwrap()
    }

    fn local_client() -> reqwest::Client {
        crate::proxy::https_ready();
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    async fn read_url(url: reqwest::Url, wait: Duration) -> String {
        let response = local_client().get(url).send().await.unwrap();
        let body = read_head(
            response,
            tokio::time::Instant::now() + wait,
            MAX_PAGE,
            false,
        )
        .await;
        String::from_utf8(body).unwrap()
    }

    async fn read_local(sent: String, length: usize, wait: Duration) -> String {
        read_url(local_page(sent, length).await, wait).await
    }

    /// A connection that breaks off mid-head keeps the whole tags that came.
    #[tokio::test]
    async fn a_head_cut_short_by_a_failed_read_is_still_read() {
        let url = broken_page(STALLED.to_owned(), 100_000).await;
        let html = read_url(url, Duration::from_secs(5)).await;
        assert!(html.ends_with("content=\"Slow\">"), "{html}");
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("Slow"));
        assert_eq!(meta.description, None);
    }

    /// How long the tests read a page that stalls. Its first bytes must arrive
    /// within it, which took over 300 ms on a busy machine.
    const STALL_TIME: Duration = Duration::from_secs(2);

    const STALLED: &str = "<html><head><meta property=\"og:title\" content=\"Slow\">\
        <meta property=\"og:description\" content=\"Half a desc";

    #[tokio::test]
    async fn a_head_cut_short_by_the_deadline_is_still_read() {
        let html = read_local(STALLED.to_owned(), 100_000, STALL_TIME).await;
        assert!(html.ends_with("content=\"Slow\">"), "{html}");
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("Slow"));
        assert_eq!(meta.description, None);
    }

    /// Through the whole preview, a stalled page still gives its title by its
    /// deadline. Its picture is on this machine, which `fetch_image` refuses
    /// without contacting it, so no public network is needed.
    #[tokio::test]
    async fn a_stalled_page_still_gives_a_preview() {
        let sent = format!(
            "<html><head><meta property=\"og:image\" content=\"http://127.0.0.1/v.jpg\">{STALLED}"
        );
        let url = local_page(sent, 100_000).await;
        // Reading stops `PARSE_TIME` before this, `STALL_TIME` from now.
        let deadline = tokio::time::Instant::now() + PARSE_TIME + STALL_TIME;
        let preview = preview_from(&local_client(), url.to_string(), url.clone(), deadline)
            .await
            .expect("a preview from what came");
        // `timeout_at` returns once its deadline has passed, so allow the
        // scheduler a moment past it.
        assert!(
            tokio::time::Instant::now() <= deadline + Duration::from_millis(100),
            "parsed within the time"
        );
        assert_eq!(preview.preview.url, url.to_string());
        assert_eq!(preview.preview.title.as_deref(), Some("Slow"));
        assert_eq!(preview.preview.description, None);
        assert_eq!(preview.thumbnail, None);
    }

    /// YouTube's tags start about 760 KiB into the page; a head like that is
    /// read whole, and the read stops where it ends.
    #[tokio::test]
    async fn a_head_as_long_as_youtubes_is_read_whole() {
        let sent = format!(
            "<html><head><script>{}</script>\
             <meta property=\"og:title\" content=\"A video\">\
             <meta property=\"og:image\" content=\"https://i.example.com/v.jpg\">\
             </head><body>{}",
            "x".repeat(800 * 1024),
            "y".repeat(64 * 1024)
        );
        // The rest of the page is never sent, so only a read that stops at the
        // head's end returns before its far deadline; socket buffering cannot
        // make bytes that were never written arrive.
        let length = sent.len() + MAX_PAGE;
        let html = tokio::time::timeout(
            Duration::from_secs(10),
            read_local(sent, length, Duration::from_secs(60)),
        )
        .await
        .expect("the read stopped at the head's end, not waiting for the rest");
        assert!(html.ends_with("content=\"https://i.example.com/v.jpg\">"));
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("A video"));
        assert_eq!(meta.image.as_deref(), Some("https://i.example.com/v.jpg"));
    }

    /// A head with no end is cut at the cap, back to its last whole tag, even
    /// when the cap falls inside a quoted value holding a `>`.
    #[tokio::test]
    async fn the_cap_keeps_only_whole_tags() {
        let sent = format!(
            "<head><meta property=\"og:title\" content=\"Kept\">\
             <meta property=\"og:description\" content=\"Tom > {}",
            "x".repeat(MAX_PAGE)
        );
        let length = sent.len() + 1000;
        let html = read_local(sent, length, Duration::from_secs(5)).await;
        assert!(html.ends_with("content=\"Kept\">"), "{}", html.len());
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("Kept"));
        assert_eq!(meta.description, None);
    }

    #[test]
    fn whole_tags_end_ignores_a_quoted_close() {
        fn end(html: &str) -> &str {
            &html[..whole_tags_end(html.as_bytes())]
        }
        assert_eq!(end("<a><meta content=\"Tom > Jer"), "<a>");
        assert_eq!(end("<a><meta content='Tom > Jer"), "<a>");
        assert_eq!(end("<title>Tom > Jer"), "<title>");
        assert_eq!(end("<meta content=it's><b"), "<meta content=it's>");
        assert_eq!(end("<meta content = \"a>b\">x"), "<meta content = \"a>b\">");
        assert_eq!(end("no tags"), "");
    }

    #[test]
    fn whole_tags_end_reads_script_text_as_text() {
        fn end(html: &str) -> &str {
            &html[..whole_tags_end(html.as_bytes())]
        }
        // In script, `<b` and an escaped quote would open a value that never closes.
        let page = "<script>if (a<b) c = 'it\\'s';</script>\
                    <meta content=\"ok\"><meta content=\"cut";
        assert_eq!(
            end(page),
            &page[..page.find("<meta content=\"cut").unwrap()]
        );
        assert_eq!(
            end("<SCRIPT type=\"x\">a<b='</Script><a><b"),
            "<SCRIPT type=\"x\">a<b='</Script><a>"
        );
        assert_eq!(end("<script>a<b='<meta>"), "<script>");
        assert_eq!(
            end("<script>a</scripture><b c='</script><meta>"),
            "<script>a</scripture><b c='</script><meta>"
        );
        assert_eq!(end("<scripts><a x='>"), "<scripts>");
        assert_eq!(end("<script>a</script ><b c='"), "<script>a</script >");
    }

    #[test]
    fn whole_tags_end_reads_style_and_title_text_as_text() {
        fn end(html: &str) -> &str {
            &html[..whole_tags_end(html.as_bytes())]
        }
        let page = "<style>a[href='x</style><meta content=\"ok\"><meta content=\"cut";
        assert_eq!(
            end(page),
            &page[..page.find("<meta content=\"cut").unwrap()]
        );
        assert_eq!(
            end("<STYLE>a<b='</Style ><a><b"),
            "<STYLE>a<b='</Style ><a>"
        );
        assert_eq!(
            end("<title>a<b c='</title><a><b"),
            "<title>a<b c='</title><a>"
        );
        assert_eq!(end("<styles><a x='>"), "<styles>");
    }

    /// A page that simply ends mid-tag loses only that tag; the text of a title
    /// it never closed stays for the title.
    #[tokio::test]
    async fn a_page_that_ends_keeps_all_but_an_unfinished_tag() {
        let read_whole = |sent: &str| {
            let sent = sent.to_owned();
            async move {
                let length = sent.len();
                read_local(sent, length, Duration::from_secs(5)).await
            }
        };
        let html = read_whole(
            "<head><meta property=\"og:title\" content=\"Kept\">\
             <meta property=\"og:description\" content=\"Partial",
        )
        .await;
        assert!(html.ends_with("content=\"Kept\">"), "{html}");
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("Kept"));
        assert_eq!(meta.description, None);

        // A quote in a comment opens no value, so the tags after it stay.
        let page = "<head><!-- set x='1 here --><meta property=\"og:title\" content=\"Kept\">";
        let html = read_whole(page).await;
        assert_eq!(html, page);
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("Kept"));

        let html = read_whole("<head><title>Fast > slow, a<b").await;
        assert_eq!(html, "<head><title>Fast > slow, a<b");
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("Fast > slow, a<b"));
    }

    #[test]
    fn common_named_entities_decode() {
        assert_eq!(
            decode("Caf&eacute; &ndash; M&Uuml;ller&hellip; &copy; 2026 &Auml; &auml;"),
            "Caf\u{e9} \u{2013} M\u{dc}ller\u{2026} \u{a9} 2026 \u{c4} \u{e4}"
        );
        assert_eq!(decode("&nosuch; &AMP;"), "&nosuch; &AMP;");
    }

    #[test]
    fn socks_proxies_resolve_names_remotely() {
        assert_eq!(
            proxy_url_for_preview("socks5://u:p@127.0.0.1:1080"),
            "socks5h://u:p@127.0.0.1:1080"
        );
        assert_eq!(
            proxy_url_for_preview("socks4://127.0.0.1:1080"),
            "socks4a://127.0.0.1:1080"
        );
        for kept in ["socks5h://u:p@h:1", "socks4a://h:1", "http://u:p@h:8080"] {
            assert_eq!(proxy_url_for_preview(kept), kept);
        }
    }

    fn base() -> reqwest::Url {
        reqwest::Url::parse("https://ex.com/a/b").unwrap()
    }

    #[test]
    fn parses_open_graph_first() {
        let html = r#"<html><head>
            <title>Tag title</title>
            <meta name="twitter:title" content="Twitter title">
            <meta name="description" content="Plain description">
            <meta name="twitter:description" content="Twitter description">
            <meta name="twitter:image" content="/twitter.png">
            <meta property="og:title" content="OG title">
            <meta property="og:description" content="OG description">
            <meta property="og:image" content="/og.png">
            </head><body></body></html>"#;
        let meta = parse_page(html, &base());
        assert_eq!(meta.title.as_deref(), Some("OG title"));
        assert_eq!(meta.description.as_deref(), Some("OG description"));
        assert_eq!(meta.image.as_deref(), Some("https://ex.com/og.png"));

        let html = r#"<head><title>Tag title</title>
            <meta name="twitter:title" content="Twitter title">
            <meta name="description" content="Plain description">
            <meta name="twitter:description" content="Twitter description">
            <meta name="twitter:image" content="/twitter.png"></head>"#;
        let meta = parse_page(html, &base());
        assert_eq!(meta.title.as_deref(), Some("Twitter title"));
        assert_eq!(meta.description.as_deref(), Some("Twitter description"));
        assert_eq!(meta.image.as_deref(), Some("https://ex.com/twitter.png"));

        let html = r#"<head><meta name="description" content="Plain description"></head>"#;
        let meta = parse_page(html, &base());
        assert_eq!(meta.description.as_deref(), Some("Plain description"));
    }

    #[test]
    fn falls_back_to_title_tag() {
        let meta = parse_page("<TITLE> Hello &amp; welcome </TITLE>", &base());
        assert_eq!(meta.title.as_deref(), Some("Hello & welcome"));
    }

    #[test]
    fn preview_title_skips_markup_in_page_text() {
        for before in [
            "<script>// Set the <title> below before the page loads.\n</script>",
            "<STYLE>/* <title> */</style>",
            "<!-- <title> -->",
            r#"<link data-example="<title>">"#,
        ] {
            let html = format!("{before}<title>News &amp; events</title>");
            let meta = parse_page(&html, &base());
            assert_eq!(meta.title.as_deref(), Some("News & events"), "{before}");
        }
    }

    #[test]
    fn preview_metadata_skips_markup_in_page_text() {
        let html = r#"<script type="text/javascript">
            const example = '<meta property="og:title" content="Sample">';
            </script>
            <!-- <meta property="og:image" content="/hidden.png"> -->
            <style>/* <meta name="description" content="Sample"> */</style>
            <meta name="twitter:title" content="News">"#;
        let meta = parse_page(html, &base());
        assert_eq!(meta.title.as_deref(), Some("News"));
        assert_eq!(meta.description, None);
        assert_eq!(meta.image, None);
    }

    #[test]
    fn tolerates_attribute_order_and_quotes() {
        let meta = parse_page(
            r#"<META content='A &#39;b&#39;' property="og:title">"#,
            &base(),
        );
        assert_eq!(meta.title.as_deref(), Some("A 'b'"));
        let meta = parse_page("<meta property=og:title content=Plain/>", &base());
        assert_eq!(meta.title.as_deref(), Some("Plain"));
        let meta = parse_page(
            r#"<meta property="og:title" content="x &#x41; &lt;">"#,
            &base(),
        );
        assert_eq!(meta.title.as_deref(), Some("x A <"));
        let meta = parse_page(
            r#"<meta property="og:title" content="a&#0;b&#7;c&#x1b;d">"#,
            &base(),
        );
        assert_eq!(meta.title.as_deref(), Some("abcd"));
    }

    #[test]
    fn stops_at_the_body() {
        let html = r#"<head></head><body><meta property="og:title" content="late">"#;
        assert_eq!(parse_page(html, &base()).title, None);
    }

    #[test]
    fn ignores_head_and_body_markers_in_scripts_styles_and_comments() {
        let html = r#"<html><head>
            <!-- </head><body> -->
            <script>const html = "</head><body>";</script>
            <style>/* <body> */</style>
            <meta property="og:title" content="After Script">
            <meta property="og:image:secure_url" content="/secure.jpg">
            </head><body><meta property="og:description" content="late"></body></html>"#;
        let meta = parse_page(html, &base());
        assert_eq!(meta.title.as_deref(), Some("After Script"));
        assert_eq!(meta.image.as_deref(), Some("https://ex.com/secure.jpg"));
        assert_eq!(meta.description, None);
    }

    #[test]
    fn supports_fallback_image_meta_keys() {
        let meta = parse_page(
            r#"<head><meta property="og:image:url" content="/url.jpg"></head>"#,
            &base(),
        );
        assert_eq!(meta.image.as_deref(), Some("https://ex.com/url.jpg"));
        let meta = parse_page(
            r#"<head><meta name="twitter:image:src" content="/tw.jpg"></head>"#,
            &base(),
        );
        assert_eq!(meta.image.as_deref(), Some("https://ex.com/tw.jpg"));
    }

    #[tokio::test]
    async fn xhtml_ignores_fake_markers_and_decodes_utf16() {
        let src = r#"<head><script><![CDATA[</script></head>]]></script><title>A </head> B</title><meta property="og:description" content="Olá"></head>"#;
        let bytes: Vec<_> = std::iter::once(0xfeff)
            .chain(src.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let response = http::Response::new(bytes).into();
        let bytes = read_head(
            response,
            tokio::time::Instant::now() + TOTAL_TIME,
            MAX_PAGE,
            true,
        )
        .await;
        let meta = parse_document(std::str::from_utf8(&bytes).unwrap(), &base(), true);
        assert_eq!(meta.title.as_deref(), Some("A </head> B"));
        assert_eq!(meta.description.as_deref(), Some("Olá"));
    }

    #[test]
    fn unclosed_title_stops_at_head_boundary() {
        let html = "<head><title>Hello</head><body>Body text</body>";
        assert_eq!(parse_page(html, &base()).title.as_deref(), Some("Hello"));
        let header_title = "<head><title>Using </header> tags</title></head>";
        assert_eq!(
            parse_page(header_title, &base()).title.as_deref(),
            Some("Using </header> tags")
        );
    }

    #[test]
    fn xhtml_handles_self_closing_script_and_style() {
        let xhtml = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head>
            <script src="/app.js"/>
            <style />
            <meta property="og:title" content="XHTML Title"/>
            </head><body></body></html>"#;
        assert_eq!(
            parse_document(xhtml, &base(), true).title.as_deref(),
            Some("XHTML Title")
        );
        // HTML treats `<script/>` as an opening raw-text tag until `</script>`.
        assert_eq!(parse_document(xhtml, &base(), false).title, None);
    }

    #[test]
    fn head_scanner_ignores_markers_across_split_chunks() {
        let chunks: &[&[u8]] = &[
            b"<html><head><!",
            b"-- </head><body> --",
            b"><script>var x = \"</HEAD>",
            b"<body>\";</scr",
            b"ipt><style>/* </head> */</st",
            b"yle><meta property=\"og:title\" content=\"Real\"></he",
            b"ad><body>tail</body>",
        ];
        let mut buf = Vec::new();
        let mut scanner = HeadScanner::new(false);
        for (index, chunk) in chunks.iter().enumerate() {
            buf.extend_from_slice(chunk);
            let done = scanner.advance(&buf);
            assert_eq!(done, index + 1 == chunks.len(), "chunk {index}");
        }
        let meta = parse_document(&String::from_utf8_lossy(&buf), &base(), false);
        assert_eq!(meta.title.as_deref(), Some("Real"));
    }

    #[test]
    fn head_scanner_handles_xhtml_self_closing_script() {
        let mut buf = Vec::new();
        let mut scanner = HeadScanner::new(true);
        buf.extend_from_slice(
            b"<head><script src=\"/a.js\"/><meta property=\"og:title\" content=\"Ok\">",
        );
        assert!(!scanner.advance(&buf));
        buf.extend_from_slice(b"</head><body></body>");
        assert!(scanner.advance(&buf));
    }

    #[test]
    fn head_scanner_skips_quoted_attributes_and_junk_linearly() {
        let mut buf = Vec::new();
        let mut scanner = HeadScanner::new(false);
        buf.extend_from_slice(
            b"<head><meta name=\"description\" content=\"Example </head > text\">",
        );
        assert!(!scanner.advance(&buf));
        buf.extend_from_slice(b"<meta property=\"og:title\" content=\"Real\"></head>");
        assert!(scanner.advance(&buf));
        let meta = parse_document(&String::from_utf8_lossy(&buf), &base(), false);
        assert_eq!(meta.title.as_deref(), Some("Real"));

        let mut junk = b"<head>".to_vec();
        junk.extend(std::iter::repeat_n(b'<', 65_536));
        junk.extend_from_slice(b"></head>");
        let mut junk_scanner = HeadScanner::new(false);
        assert!(junk_scanner.advance(&junk));
    }

    #[test]
    fn unquoted_attribute_quotes_do_not_break_tag_scanning() {
        let html = r#"<head>
            <script data-x=don't></script>
            <meta property="og:title" content="Real">
            </head>"#;
        assert_eq!(parse_page(html, &base()).title.as_deref(), Some("Real"));

        let mut buf = Vec::new();
        let mut scanner = HeadScanner::new(false);
        buf.extend_from_slice(b"<head><script data-x=don");
        assert!(!scanner.advance(&buf));
        buf.extend_from_slice(b"'t></script><meta property=\"og:title\" content=\"Real\">");
        assert!(!scanner.advance(&buf));
        buf.extend_from_slice(b"</head><body></body>");
        assert!(scanner.advance(&buf));
        let meta = parse_document(&String::from_utf8_lossy(&buf), &base(), false);
        assert_eq!(meta.title.as_deref(), Some("Real"));

        let quoted_gt = r#"<head>
            <script data-x="a > b" data-y=it's></script>
            <meta property="og:title" content="QuotedGt">
            </head>"#;
        assert_eq!(
            parse_page(quoted_gt, &base()).title.as_deref(),
            Some("QuotedGt")
        );

        let title_gt = r#"<head><title data-x="a > b">TitleGt</title></head>"#;
        assert_eq!(
            parse_page(title_gt, &base()).title.as_deref(),
            Some("TitleGt")
        );
    }

    #[test]
    fn unrecognized_tag_quoted_attributes_do_not_trigger_elements() {
        let chunks: &[&[u8]] = &[
            b"<head><link rel=\"alternate\" title=\"Example <script>",
            b" and </head><body> text\" href=\"/feed\">",
            b"<customlongtagname data-x=\"</head>\">",
            b"<meta property=\"og:title\" content=\"Real\">",
            b"</head><body></body>",
        ];
        let mut buf = Vec::new();
        let mut scanner = HeadScanner::new(false);
        for (index, chunk) in chunks.iter().enumerate() {
            buf.extend_from_slice(chunk);
            let done = scanner.advance(&buf);
            assert_eq!(done, index + 1 == chunks.len(), "chunk {index}");
        }
        let meta = parse_document(&String::from_utf8_lossy(&buf), &base(), false);
        assert_eq!(meta.title.as_deref(), Some("Real"));
    }

    #[test]
    fn collapses_whitespace_and_caps_length() {
        let html = format!(
            "<title>a\n\t  b</title><meta name=description content=\"{}\">",
            "é".repeat(700)
        );
        let meta = parse_page(&html, &base());
        assert_eq!(meta.title.as_deref(), Some("a b"));
        assert_eq!(meta.description.unwrap().chars().count(), 600);
        let html = format!("<title>{}</title>", "x".repeat(400));
        assert_eq!(
            parse_page(&html, &base()).title.unwrap().chars().count(),
            300
        );
    }

    #[test]
    fn resolves_relative_image() {
        let meta = parse_page(r#"<meta property="og:image" content="/img.png">"#, &base());
        assert_eq!(meta.image.as_deref(), Some("https://ex.com/img.png"));
        let meta = parse_page(
            r#"<meta property="og:image" content="javascript:x">"#,
            &base(),
        );
        assert_eq!(meta.image, None);
    }

    #[test]
    fn empty_values_are_none() {
        let meta = parse_page(r#"<meta property="og:title" content="">"#, &base());
        assert_eq!(meta.title, None);
        assert_eq!(meta.description, None);
        assert_eq!(meta.image, None);
    }

    #[test]
    fn survives_junk() {
        let mut html = "<".repeat(1 << 20);
        assert_eq!(parse_page(&html, &base()), PageMeta::default());
        let mut state = 0x2545_f491_4f6c_dd1du64;
        html.clear();
        while html.len() < 1 << 20 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            html.push(char::from_u32((state % 0x3000) as u32).unwrap_or('<'));
            if state.is_multiple_of(7) {
                html.push_str("<meta ");
            }
        }
        let meta = parse_page(&html, &base());
        assert_eq!(meta, PageMeta::default());
    }

    #[test]
    fn local_ips() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.74",
            "169.254.1.1",
            "0.0.0.0",
            "0.0.0.1",
            "0.1.2.3",
            "0.255.255.255",
            "::ffff:0.1.2.3",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:192.168.0.1",
            "100.64.0.1",
            "255.255.255.255",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "192.0.0.8",
            "198.18.0.1",
            "198.19.255.255",
            "ff02::1",
            "fec0::1",
            "::192.168.0.1",
            "::8.8.8.8",
            "64:ff9b::c0a8:101",
            "64:ff9b::7f00:1",
            "2002:c0a8:101::1",
            "2002:7f00:1::",
        ] {
            assert!(is_local_ip(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "2606:4700::1111",
            "100.128.0.1",
            "198.20.0.1",
            "192.0.1.1",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(!is_local_ip(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn decoded(jpeg: &[u8]) -> (image::ImageFormat, u32, u32) {
        let format = image::guess_format(jpeg).unwrap();
        let image = image::load_from_memory(jpeg).unwrap();
        (format, image.width(), image.height())
    }

    #[test]
    fn thumbnail_shrinks_to_300() {
        let out = thumbnail(&png(1200, 600)).unwrap();
        assert_eq!(decoded(&out), (image::ImageFormat::Jpeg, 300, 150));
    }

    #[test]
    fn thumbnail_keeps_small() {
        let out = thumbnail(&png(200, 100)).unwrap();
        assert_eq!(decoded(&out), (image::ImageFormat::Jpeg, 200, 100));
    }

    #[test]
    fn thumbnail_lays_transparency_on_white() {
        let clear = image::RgbaImage::from_pixel(100, 100, image::Rgba([0, 0, 0, 0]));
        let mut png = std::io::Cursor::new(Vec::new());
        clear.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let out = thumbnail(png.get_ref()).unwrap();
        let pixel = image::load_from_memory(&out).unwrap().to_rgb8()[(50, 50)];
        assert!(pixel.0.iter().all(|&c| c > 240), "{pixel:?}");
    }

    #[test]
    fn thumbnail_rejects_garbage_and_pixels() {
        assert_eq!(thumbnail(b"not an image"), None);
        assert_eq!(thumbnail(&png(1, 1)), None);
        assert_eq!(thumbnail(&png(15, 400)), None);
    }

    /// The CRC-32 a PNG chunk carries over its type and data.
    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
            crc
        })
    }

    /// `png` with its header claiming another size, and a valid CRC.
    fn png_claiming(png: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut out = png.to_vec();
        out[16..20].copy_from_slice(&width.to_be_bytes());
        out[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&out[12..29]);
        out[29..33].copy_from_slice(&crc.to_be_bytes());
        out
    }

    #[test]
    fn thumbnail_refuses_huge_claims_before_decoding() {
        let started = std::time::Instant::now();
        let small = png(100, 100);
        assert_eq!(thumbnail(&png_claiming(&small, 60000, 60000)), None);
        // A real picture over the cap is refused too.
        assert_eq!(thumbnail(&png(8193, 20)), None);
        assert_eq!(thumbnail(&png(20, 8193)), None);
        assert!(thumbnail(&png(8192, 20)).is_some());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn downloaded_picture_checks_dimensions_without_reducing_quality() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("preview.jpg");
        let small = png(640, 360);
        for (bytes, accepted) in [
            (small.clone(), true),
            (b"not an image".to_vec(), false),
            (png_claiming(&small, 60000, 60000), false),
            (png_claiming(&small, 8192, 8192), false),
            (png_claiming(&small, 4096, 4096), false),
            (png_claiming(&small, 8193, 100), false),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(valid_picture(&path), accepted);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn only_youtube_pages_reach_late_video_metadata() {
        use reqwest::ResponseBuilderExt as _;
        let mut html = " ".repeat(850 * 1024);
        html.push_str(r#"<meta property="og:title" content="Video"><meta property="og:image" content="/poster.jpg">"#);
        html.push_str(&" ".repeat(200 * 1024));
        html.push_str(r#"<meta property="og:description" content="Past 1 MiB">"#);
        for host in ["www.youtube.com", "youtu.be", "youtube.com.example.org"] {
            let response = http::Response::builder()
                .url(reqwest::Url::parse(&format!("https://{host}/watch?v=example")).unwrap())
                .body(html.clone())
                .unwrap();
            let deadline = tokio::time::Instant::now() + TOTAL_TIME;
            let meta = read_page(response.into(), deadline, deadline, false)
                .await
                .unwrap();
            if host == "youtube.com.example.org" {
                assert_eq!(meta, PageMeta::default());
            } else {
                assert_eq!(meta.title.as_deref(), Some("Video"));
                assert_eq!(meta.image, Some(format!("https://{host}/poster.jpg")));
                assert_eq!(meta.description, None);
            }
        }
    }

    #[tokio::test]
    async fn fetch_refuses_local_without_network() {
        for url in ["http://127.0.0.1:9/", "http://printer.local/"] {
            let result = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                fetch(url.into(), Clients::default()),
            )
            .await
            .expect("refused before any connection");
            assert!(result.is_none(), "{url}");
        }
    }

    #[tokio::test]
    async fn read_head_keeps_the_head_within_its_limit() {
        let page = |body: &str| reqwest::Response::from(http::Response::new(body.to_owned()));
        let head = read_head(
            page(&"<meta a=b>".repeat(10)),
            tokio::time::Instant::now() + TOTAL_TIME,
            10,
            false,
        )
        .await;
        assert_eq!(head.len(), 10);
    }

    #[tokio::test]
    async fn read_head_does_not_wait_for_the_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            let chunk = |text: &str| format!("{:x}\r\n{text}\r\n", text.len());
            let start = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/html\r\n",
                "Transfer-Encoding: chunked\r\n\r\n",
            );
            socket.write_all(start.as_bytes()).await.unwrap();
            for part in ["<html><head><title>t</title></HE", "AD><body>"] {
                socket.write_all(chunk(part).as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        crate::proxy::https_ready();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap();
        let head = tokio::time::timeout(
            Duration::from_secs(5),
            read_head(
                response,
                tokio::time::Instant::now() + TOTAL_TIME,
                DEFAULT_PAGE_LIMIT,
                false,
            ),
        )
        .await
        .expect("read_head stops at </head>");
        assert!(String::from_utf8(head).unwrap().contains("<head>"));
        server.abort();
    }

    #[test]
    fn youtube_links_name_their_video() {
        let id = |url: &str| youtube_id(&reqwest::Url::parse(url).unwrap());
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?t=42",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(id(url).as_deref(), Some("dQw4w9WgXcQ"), "{url}");
        }
        for url in [
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/watch?v=short",
            "https://example.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(id(url), None, "{url}");
        }
    }

    #[tokio::test]
    async fn resolver_refuses_localhost() {
        use reqwest::dns::Resolve;
        let result = GuardedResolver.resolve("localhost".parse().unwrap()).await;
        assert!(result.is_err());
    }

    #[test]
    fn local_names() {
        for name in ["localhost", "LOCALHOST.", "a.localhost", "printer.local"] {
            assert!(is_local_name(name), "{name}");
        }
        for name in ["example.com", "localhost.example.com"] {
            assert!(!is_local_name(name), "{name}");
        }
    }

    #[test]
    fn literal_hosts() {
        let allowed = |url: &str| literal_host_allowed(&reqwest::Url::parse(url).unwrap());
        assert!(!allowed("http://192.168.1.1/"));
        assert!(!allowed("https://[::1]/"));
        assert!(!allowed("https://localhost/"));
        assert!(!allowed("ftp://ex.com/"));
        assert!(allowed("https://ex.com/"));
    }
}
