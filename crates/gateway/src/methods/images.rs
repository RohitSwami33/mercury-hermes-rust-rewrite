//! Upstream `image.attach` / `image.attach_bytes` / `image.detach`
//! (`tui_gateway/methods_prompt.py`): stage an image into the session
//! authority, exactly like `file.attach` stages via
//! `Attachment::capture*` into `authority.staged`. `prompt.submit` hands
//! a copy of the staged snapshot to the turn it admits; admission does
//! not clear the staged set (the pre-existing `file.attach` retention:
//! the staged map is the session allowlist later submissions re-check),
//! so an entry stays staged — and counts toward the staged caps — until
//! `image.detach` removes it or a route handoff clears the staged set.
//! The path variant reads a host file, so it
//! is local-native only; the bytes variant and detach work for any peer
//! that may attach files to the session (members included, behind the
//! `attach_files` publication gate `file.attach` uses).
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

/// Upstream `_IMAGE_EXTENSIONS` (upstream `cli.py`). `.bmp` stays listed for
/// parity; the Mercury attachment substrate derives media from magic bytes
/// and cannot store BMP, so BMP content refuses at capture.
const IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];

/// Strict contract keys (pinned `ImageAttachParams` / `ImageAttachBytesParams`
/// / `ImageDetachParams`, all `additionalProperties: false`), like the
/// worker handlers' exact-key rule.
pub(super) fn image_params(params: &Value, allowed: &[&str], required: &[&str]) -> std::result::Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|name| !object.contains_key(*name))
    {
        return Err(RpcError::invalid(
            "params carry missing or unexpected keys",
        ));
    }
    // `profile` is string-or-null in every schema; the dispatch gate above
    // already refused a foreign profile label.
    optional_string(params, "profile")?;
    Ok(())
}

fn required_text(params: &Value, name: &str, message: &str) -> std::result::Result<String, RpcError> {
    let value = required_string(params, name)?.trim();
    if value.is_empty() {
        Err(RpcError::invalid(message.to_owned()))
    } else {
        Ok(value.to_owned())
    }
}

fn too_large(size: usize) -> RpcError {
    RpcError::invalid(format!(
        "image too large ({size} bytes; cap is {} MiB)",
        mercury_engine::MAX_ATTACHMENT_BYTES / (1024 * 1024)
    ))
}

const MAX_RENDER_BYTES: u64 = 32 * 1024 * 1024;

fn render_dimension(params: &Value, name: &str) -> std::result::Result<u32, RpcError> {
    let value = params[name]
        .as_u64()
        .ok_or_else(|| RpcError::invalid(format!("{name} must be a positive integer")))?;
    if value == 0 || value > 2048 {
        return Err(RpcError::invalid(format!(
            "{name} must contain 1-2048 cells"
        )));
    }
    Ok(value as u32)
}

/// The pinned `ImageGenerateResult` shape: `available` always present,
/// every other field explicit (null when not applicable), like
/// `render_off`.
fn generate_result(
    available: bool,
    success: Option<bool>,
    image: Option<String>,
    image_data: Option<String>,
    error: Option<String>,
) -> Value {
    json!({"available":available,"success":success,"image":image,
        "image_data":image_data,"error":error})
}

fn render_off() -> Value {
    json!({"mode":"off","cols":Value::Null,"rows":Value::Null,"color":Value::Null,
        "transmit":Value::Null,"placeholder":Value::Null,"cells":Value::Null})
}

/// Pure layout of one bounded image file: unicode half-block cells
/// (`[top rgba, bottom rgba]` per cell), or a kitty graphics transmission
/// with bare placeholder rows when the caller advertises kitty graphics.
/// Anything unreadable answers `off`.
fn render_image_layout(path: PathBuf, cols: u32, rows: u32, graphics: bool, terminal: &str) -> Value {
    // Metadata first: a FIFO (or other non-regular file) must answer off
    // without opening it, where a read would block until a writer appears.
    // The bounded take below also caps a file that grows after the check.
    let Ok(metadata) = std::fs::metadata(&path) else {
        return render_off();
    };
    if !metadata.is_file() || metadata.len() > MAX_RENDER_BYTES {
        return render_off();
    }
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(&path) else {
        return render_off();
    };
    let mut bytes = Vec::new();
    if file.take(MAX_RENDER_BYTES + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() as u64 > MAX_RENDER_BYTES
    {
        return render_off();
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    let decoded = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|mut reader| {
            reader.limits(limits);
            reader.decode().ok()
        });
    let Some(decoded) = decoded else {
        return render_off();
    };
    if terminal == "kitty" && graphics {
        let resized = decoded.resize_exact(
            cols.saturating_mul(8).max(1),
            rows.saturating_mul(8).max(1),
            image::imageops::FilterType::Triangle,
        );
        let mut png = Vec::new();
        if resized
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .is_err()
        {
            return render_off();
        }
        let encoded = STANDARD.encode(&png);
        let mut transmit = String::new();
        let mut chunks = encoded.as_bytes().chunks(4096).peekable();
        while let Some(chunk) = chunks.next() {
            let more = chunks.peek().is_some();
            let text = std::str::from_utf8(chunk).unwrap_or_default();
            if transmit.is_empty() {
                transmit.push_str(&format!(
                    "\u{1b}_Ga=T,f=100,c={cols},r={rows},i=1,m={m};{text}\u{1b}\\",
                    m = if more { 1 } else { 0 }
                ));
            } else {
                transmit.push_str(&format!(
                    "\u{1b}_Gm={m};{text}\u{1b}\\",
                    m = if more { 1 } else { 0 }
                ));
            }
        }
        let placeholder: Vec<String> = (0..rows)
            .map(|_| "\u{10ffff}".repeat(cols as usize))
            .collect();
        return json!({"mode":"kitty","cols":cols,"rows":rows,"color":Value::Null,
            "transmit":transmit,"placeholder":placeholder,"cells":Value::Null});
    }
    let resized = decoded
        .resize_exact(cols, rows.saturating_mul(2), image::imageops::FilterType::Triangle)
        .to_rgba8();
    let cells: Vec<Vec<Vec<u32>>> = (0..rows)
        .map(|row| {
            (0..cols)
                .map(|col| {
                    let top = resized.get_pixel(col, row * 2).0;
                    let bottom = resized.get_pixel(col, row * 2 + 1).0;
                    vec![
                        top[0] as u32, top[1] as u32, top[2] as u32, top[3] as u32,
                        bottom[0] as u32, bottom[1] as u32, bottom[2] as u32, bottom[3] as u32,
                    ]
                })
                .collect()
        })
        .collect();
    json!({"mode":"unicode","cols":cols,"rows":rows,"color":Value::Null,
        "transmit":Value::Null,"placeholder":Value::Null,"cells":cells})
}

// The substrate snapshot cap is the one honest limit for every entry
// point; `Attachment::capture_bytes` enforces it again at staging.
enum PayloadError {
    Invalid(&'static str),
    TooLarge(usize),
}

fn decode_base64_payload(text: &str) -> std::result::Result<Vec<u8>, PayloadError> {
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let cap = mercury_engine::MAX_ATTACHMENT_BYTES as usize;
    // Valid base64 carries at most two padding characters, at the end.
    // Refuse more before any size arithmetic: an all-`=` oversize payload
    // would otherwise underflow the estimate below.
    let padding = cleaned.len() - cleaned.trim_end_matches('=').len();
    if padding > 2 {
        return Err(PayloadError::Invalid("data is not valid base64"));
    }
    if cleaned.len() > 4 * cap.div_ceil(3) {
        let estimate = cleaned
            .len()
            .saturating_mul(3)
            .saturating_div(4)
            .saturating_sub(padding);
        return Err(PayloadError::TooLarge(estimate));
    }
    let data = STANDARD
        .decode(&cleaned)
        .map_err(|_| PayloadError::Invalid("data is not valid base64"))?;
    if data.is_empty() {
        return Err(PayloadError::Invalid("image is empty"));
    }
    if data.len() > cap {
        return Err(PayloadError::TooLarge(data.len()));
    }
    Ok(data)
}

/// Upstream `_decode_attach_payload(mime_prefix="image/")`: an optional
/// `data:image/...;base64,` wrapper and all whitespace are stripped, the
/// size cap refuses before decoding when the base64 text is already too
/// long, and decoding is strict. The payload carries no client data into
/// errors: refusal messages are static apart from the byte count.
fn decode_image_base64(raw: &str) -> std::result::Result<Vec<u8>, RpcError> {
    let mut text = raw.trim();
    if text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("data:")) {
        let rest = &text[5..];
        let valid = rest.find(',').is_some_and(|comma| {
            let header = &rest[..comma];
            header.starts_with("image/")
                && header.ends_with(";base64")
                && header[6..header.len() - 7]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
        });
        if !valid {
            return Err(RpcError::invalid("data is not valid base64"));
        }
        text = &rest[rest.find(',').unwrap() + 1..];
    }
    decode_base64_payload(text).map_err(|error| match error {
        PayloadError::Invalid(message) => RpcError::invalid(message),
        PayloadError::TooLarge(size) => too_large(size),
    })
}

/// The media type a `data:image/...;base64,` wrapper declares, lowercased,
/// when the wrapper has the valid shape `decode_image_base64` accepts.
/// `None` for a bare payload (nothing declared). Callers compare it
/// against the magic-byte media type, exactly like the OpenAI adapter.
fn data_url_declared_media(raw: &str) -> Option<String> {
    let text = raw.trim();
    text.get(..5).filter(|head| head.eq_ignore_ascii_case("data:"))?;
    let (header, _) = text[5..].split_once(',')?;
    let header = header.to_ascii_lowercase();
    let declared = header.strip_suffix(";base64")?;
    declared.starts_with("image/").then(|| declared.to_owned())
}

/// The media type an extension honestly declares, for mismatch checks.
fn extension_media(ext: &str) -> Option<&'static str> {
    match ext {
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".gif" => Some("image/gif"),
        ".webp" => Some("image/webp"),
        ".bmp" => Some("image/bmp"),
        _ => None,
    }
}

fn media_extension(media: &str) -> &'static str {
    match media {
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".png",
    }
}

/// One decoded OpenAI `image_url` data-URL part, ready to stage through
/// `Attachment::capture_bytes`. The name derives from the magic-byte
/// media type, never from client-supplied text.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ImageDataPart {
    pub name: String,
    pub media_type: String,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for ImageDataPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ImageDataPart({} {}, {} bytes)",
            self.media_type,
            self.name,
            self.data.len()
        )
    }
}

/// Why a data URL refused. Messages are static: the URL (and its base64
/// payload) never reaches an error, a log line, or a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageDataError {
    Invalid,
    RemoteUrl,
    UnsupportedType,
    TypeMismatch,
    TooLarge,
}

impl ImageDataError {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Invalid => "image_url must carry a base64 data URL".into(),
            Self::RemoteUrl => {
                "Remote image URLs are not fetched; send the image as a data URL".into()
            }
            Self::UnsupportedType => {
                "Only PNG, JPEG, GIF and WebP image data is supported".into()
            }
            Self::TypeMismatch => "Declared image type does not match the image data".into(),
            Self::TooLarge => format!(
                "Image exceeds the {} MiB attachment limit",
                mercury_engine::MAX_ATTACHMENT_BYTES / (1024 * 1024)
            ),
        }
    }
}

/// Strict OpenAI `image_url` decoding: only a `data:image/...;base64`
/// URL whose declared type equals the magic-byte type is accepted, at
/// the shared per-image size cap. Remote URLs refuse instead of being
/// fetched; every other shape refuses rather than being dropped.
pub(crate) fn decode_image_data_url(url: &str) -> std::result::Result<ImageDataPart, ImageDataError> {
    let text = url.trim();
    let Some(rest) = text.get(..5).filter(|head| head.eq_ignore_ascii_case("data:")).map(|_| &text[5..]) else {
        return Err(if text.contains("://") {
            ImageDataError::RemoteUrl
        } else {
            ImageDataError::Invalid
        });
    };
    let Some((header, payload)) = rest.split_once(',') else {
        return Err(ImageDataError::Invalid);
    };
    let header = header.to_ascii_lowercase();
    let Some(declared) = header.strip_suffix(";base64") else {
        return Err(ImageDataError::Invalid);
    };
    if !declared.starts_with("image/") {
        return Err(ImageDataError::UnsupportedType);
    }
    let data = decode_base64_payload(payload).map_err(|error| match error {
        PayloadError::Invalid(_) => ImageDataError::Invalid,
        PayloadError::TooLarge(_) => ImageDataError::TooLarge,
    })?;
    let media = Attachment::validate_bytes("image", &data)
        .map_err(|_| ImageDataError::UnsupportedType)?;
    if !media.starts_with("image/") {
        return Err(ImageDataError::UnsupportedType);
    }
    if declared != media {
        return Err(ImageDataError::TypeMismatch);
    }
    Ok(ImageDataPart {
        name: format!("image{}", media_extension(media)),
        media_type: media.to_owned(),
        data,
    })
}

/// Upstream `_sniff_image_ext`: the filename suffix wins, else magic bytes
/// (WebP is the RIFF container), else `.png`.
fn sniff_image_ext(data: &[u8], hint_name: &str) -> String {
    if let Some(ext) = extension_of(hint_name) {
        return ext;
    }
    let head = &data[..data.len().min(16)];
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return ".webp".into();
    }
    for (signature, ext) in [
        (&b"\x89PNG\r\n\x1a\n"[..], ".png"),
        (&b"\xff\xd8\xff"[..], ".jpg"),
        (&b"GIF87a"[..], ".gif"),
        (&b"GIF89a"[..], ".gif"),
        (&b"BM"[..], ".bmp"),
    ] {
        if head.starts_with(signature) {
            return ext.into();
        }
    }
    ".png".into()
}

fn extension_of(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let dot = base.rfind('.')?;
    (dot > 0 && dot + 1 < base.len()).then(|| base[dot..].to_ascii_lowercase())
}

/// Upstream `_sanitize_attachment_name`: basename only, control characters
/// replaced, surrounding dots trimmed, `"attachment"` when nothing remains.
pub(super) fn sanitize_image_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_matches('.');
    let clean: String = clean.chars().take(1024).collect();
    if clean.is_empty() {
        "attachment".into()
    } else {
        clean
    }
}

/// Width/height from the image header, mirroring upstream `_image_meta`
/// (PIL when readable). `None` omits width/height/token_estimate entirely.
pub(super) fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| -> Option<u32> {
        data.get(at..at + 4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
    };
    let le16 = |at: usize| -> Option<u32> {
        data.get(at..at + 2)
            .map(|bytes| u32::from(u16::from_le_bytes(bytes.try_into().unwrap())))
    };
    let le24 = |at: usize| -> Option<u32> {
        data.get(at..at + 3)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]))
    };
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return match data.get(12..16) {
            Some(b"VP8X") => Some((le24(24)? + 1, le24(27)? + 1)),
            Some(b"VP8 ") => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            Some(b"VP8L") => {
                let bits = u32::from_le_bytes(data.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    if data.starts_with(&[0xff, 0xd8]) {
        let mut at = 2;
        while at + 1 < data.len() {
            if data[at] != 0xff {
                at += 1;
                continue;
            }
            let mut marker_at = at + 1;
            while data.get(marker_at) == Some(&0xff) {
                marker_at += 1;
            }
            let marker = *data.get(marker_at)?;
            if marker == 0xd8 || marker == 0xd9 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                at = marker_at + 1;
                continue;
            }
            let segment = usize::from(
                u16::from_be_bytes([
                    *data.get(marker_at + 1)?,
                    *data.get(marker_at + 2)?,
                ]),
            );
            if segment < 2 {
                return None;
            }
            if matches!(marker, 0xc0 | 0xc1 | 0xc2) {
                let height = u32::from_be_bytes([0, 0, *data.get(marker_at + 4)?, *data.get(marker_at + 5)?]);
                let width = u32::from_be_bytes([0, 0, *data.get(marker_at + 6)?, *data.get(marker_at + 7)?]);
                return Some((width, height));
            }
            at = marker_at + 1 + segment;
        }
    }
    None
}

/// The upstream `_attached_image_result` reply: `{attached, path, count,
/// ...extra, ..._image_meta}`. Mercury stages a content-addressed snapshot,
/// so `path` is the staged snapshot path `file.attach` returns and
/// `prompt.submit` hands to the admitted turn, and `count` is the staged
/// set size.
fn attached_image_result(path: &str, name: &str, count: usize, data: &[u8], extra: &[(&str, Value)]) -> Value {
    let mut result = json!({
        "attached": true,
        "path": path,
        "count": count,
        "name": name,
    });
    for (key, value) in extra {
        result[key] = value.clone();
    }
    if let Some((width, height)) = image_dimensions(data) {
        result["width"] = json!(width);
        result["height"] = json!(height);
        // 512px tiles at ~85 tokens/tile (upstream's cross-provider hint).
        let tiles = if width > 0 && height > 0 {
            usize::try_from(width).unwrap_or(usize::MAX).div_ceil(512)
                * usize::try_from(height).unwrap_or(usize::MAX).div_ceil(512)
        } else {
            0
        };
        result["token_estimate"] = json!(tiles * 85);
    }
    result
}

/// Split a leading path token (quoted, or with `\ ` escapes kept inside
/// the token) from trailing free-form text, as upstream's drop split does.
fn split_path_input(raw: &str) -> (String, String) {
    let raw = raw.trim();
    if raw.is_empty() {
        return (String::new(), String::new());
    }
    let mut chars = raw.char_indices().peekable();
    if let Some((_, quote)) = chars.next().filter(|(_, c)| *c == '"' || *c == '\'') {
        let mut escaped = false;
        for (index, c) in chars {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                return (raw[1..index].to_owned(), raw[index + c.len_utf8()..].trim().to_owned());
            }
        }
        return (raw[1..].to_owned(), String::new());
    }
    let mut end = raw.len();
    let mut escaped_space = false;
    for (index, c) in raw.char_indices() {
        if escaped_space {
            escaped_space = false;
            continue;
        }
        if c == '\\' && raw[index + 1..].starts_with(' ') {
            escaped_space = true;
        } else if c == ' ' {
            end = index;
            break;
        }
    }
    (raw[..end].replace("\\ ", " "), raw[end..].trim().to_owned())
}

/// Expand `$VAR` / `${VAR}` references; unknown names stay literal, as
/// upstream's `expandvars` leaves them.
fn expand_env_vars(token: &str) -> String {
    let expand = |name: &str, raw: &str| std::env::var(name).unwrap_or_else(|_| raw.to_owned());
    let mut out = String::new();
    let mut chars = token.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
        } else if chars.peek() == Some(&'{') {
            chars.next();
            let mut name = String::new();
            let mut closed = false;
            for inner in chars.by_ref() {
                if inner == '}' {
                    closed = true;
                    break;
                }
                name.push(inner);
            }
            if closed && !name.is_empty() {
                out.push_str(&expand(&name, &format!("${{{name}}}")));
            } else {
                out.push_str("${");
                out.push_str(&name);
                if closed {
                    out.push('}');
                }
            }
        } else {
            let mut name = String::new();
            while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_') {
                name.push(chars.next().unwrap());
            }
            if name.is_empty() {
                out.push('$');
            } else {
                out.push_str(&expand(&name, &format!("${name}")));
            }
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve one dropped-path token to an existing file: quotes, `file://`,
/// `~`, and environment references expand; a relative token resolves
/// against the session's working directory. Anything that is not an
/// existing file is `None`, never a guessed path.
fn resolve_attachment_path(raw: &str, base: &Path) -> Option<PathBuf> {
    let mut token = raw.trim();
    if token.len() >= 2 {
        let mut faces = token.chars();
        let (first, last) = (faces.next()?, faces.next_back()?);
        if first == last && (first == '"' || first == '\'') {
            token = token[first.len_utf8()..token.len() - last.len_utf8()].trim();
        }
    }
    let mut token = token.replace("\\ ", " ");
    if token.is_empty() {
        return None;
    }
    if let Some(rest) = token.strip_prefix("file://") {
        token = match rest.strip_prefix("//") {
            Some(after) => match after.find('/') {
                Some(at) if after[..at].is_empty() || &after[..at] == "localhost" => after[at..].to_owned(),
                Some(_) => format!("//{after}"),
                None => "/".to_owned(),
            },
            None => rest.to_owned(),
        };
        token = percent_decode(&token);
    }
    if token == "~" {
        if let Some(home) = std::env::home_dir() {
            token = home.display().to_string();
        }
    } else if let Some(rest) = token.strip_prefix("~/") {
        if let Some(home) = std::env::home_dir() {
            token = home.join(rest).display().to_string();
        }
    }
    token = expand_env_vars(&token);
    #[cfg(not(windows))]
    {
        let bytes = token.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\') && bytes[0].is_ascii_alphabetic() {
            token = format!("/mnt/{}/{}", (bytes[0] as char).to_lowercase(), &token[3..]);
        }
    }
    let path = Path::new(&token);
    let path = if path.is_absolute() { path.to_path_buf() } else { base.join(path) };
    let resolved = fs::canonicalize(&path).ok()?;
    resolved.is_file().then_some(resolved)
}

fn drop_is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&format!(".{}", ext.to_lowercase()).as_str()))
}

/// Detect a terminal file drop at the start of composer text: the whole
/// input, its first path token, or (unquoted only) the longest leading
/// span of an existing file when the path itself contains spaces.
/// Returns the resolved file, whether its extension names an image the
/// attachment substrate can store, and the remaining text.
fn detect_file_drop(text: &str, base: &Path) -> Option<(PathBuf, bool, String)> {
    let stripped = text.trim();
    if stripped.is_empty() {
        return None;
    }
    let quoted = matches!(stripped.chars().next(), Some('"' | '\''));
    let unquoted = if quoted { &stripped[1..] } else { stripped };
    let bytes = unquoted.as_bytes();
    let starts_like_path = unquoted.starts_with('/')
        || unquoted.starts_with('$')
        || unquoted.starts_with('~')
        || unquoted.starts_with("./")
        || unquoted.starts_with("../")
        || (!quoted && unquoted.starts_with("file://"))
        || (bytes.len() >= 3
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\')
            && bytes[0].is_ascii_alphabetic());
    if !starts_like_path {
        return None;
    }
    let found = |path: PathBuf, remainder: String| {
        let is_image = drop_is_image(&path);
        Some((path, is_image, remainder))
    };
    if let Some(path) = resolve_attachment_path(stripped, base) {
        return found(path, String::new());
    }
    let (first, remainder) = split_path_input(stripped);
    if let Some(path) = resolve_attachment_path(&first, base) {
        return found(path, remainder);
    }
    if !quoted && stripped.contains(' ') {
        for at in stripped.match_indices(' ').rev().map(|(index, _)| index) {
            if let Some(path) = resolve_attachment_path(stripped[..at].trim_end(), base) {
                return found(path, stripped[at + 1..].trim().to_owned());
            }
        }
    }
    None
}

/// The `aspect_ratio` shape: a named value or a positive decimal
/// ratio (`W:H` or a bare decimal), bounded and control-free.
/// Anything else refuses instead of reaching the prompt unchecked.
fn image_aspect_ratio(params: &Value) -> std::result::Result<Option<String>, RpcError> {
    let Some(raw) = optional_string(params, "aspect_ratio")? else {
        return Ok(None);
    };
    let aspect = raw.trim();
    if aspect.is_empty() {
        return Ok(None);
    }
    fn positive_number(part: &str) -> bool {
        !part.is_empty()
            && part.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.')
            && part
                .parse::<f64>()
                .is_ok_and(|value| value.is_finite() && value > 0.0 && value <= 1000.0)
    }
    let named = matches!(
        aspect.to_ascii_lowercase().as_str(),
        "square" | "portrait" | "landscape" | "wide" | "tall"
    );
    let ratio = match aspect.split_once(':') {
        Some((width, height)) => positive_number(width) && positive_number(height),
        None => positive_number(aspect),
    };
    if aspect.len() > 32
        || aspect.chars().any(char::is_control)
        || (!named && !ratio)
    {
        return Err(RpcError::invalid(
            "aspect_ratio must be a named shape (square, portrait, landscape, wide, tall) or a W:H ratio",
        ));
    }
    Ok(Some(aspect.to_owned()))
}

/// Portal availability without network work: a configured provider
/// key (used as-is by the attempt) or a credential the resolver
/// would find — a sign-in or the free-tier welcome credential.
/// `credential_available` is that presence half (see
/// `portal::credential_available`), passed in so the derivation
/// itself is testable without a Portal fixture.
pub(super) fn portal_image_available(provider: &mercury_engine::Config, credential_available: bool) -> bool {
    !provider.api_key.trim().is_empty() || credential_available
}

/// The configured Portal provider as-is (its own key and model),
/// when it carries a key. `None` means the caller resolves the
/// Portal sign-in through `petgen::portal_config()` instead of
/// discarding the configured key and model.
pub(super) fn configured_portal_image_config(
    provider: &mercury_engine::Config,
    portal_provider: bool,
) -> Option<mercury_engine::Config> {
    (portal_provider && !provider.api_key.trim().is_empty()).then(|| provider.clone())
}

/// The over-`max_bytes` result shape. Contract choice: `success`
/// is true only when the caller receives something usable — a
/// provider URL handed back as `image` with `error` null (the
/// caller falls back to the URL). With neither inline data (over
/// the caller's cap) nor a URL, generation yielded nothing the
/// caller can use, so `success` is false with the explanatory
/// error kept.
pub(super) fn over_cap_generate_result(url: Option<String>) -> Value {
    match url {
        Some(url) => generate_result(true, Some(true), Some(url), None, None),
        None => generate_result(
            true,
            Some(false),
            None,
            None,
            Some(
                "Generated image exceeds max_bytes and the provider returned no URL"
                    .to_owned(),
            ),
        ),
    }
}


impl Shared {
    /// Stage one image into `authority.staged` under the same
    /// native-route fence and member publication `attach_file` uses (the
    /// caller holds the admissions lock). `preview` is the attachment's
    /// identity computed without writing its blob; the staged caps are
    /// checked against it under the view lock, and `capture` (the blob
    /// write) runs only after they pass, so refused staging leaves no
    /// new blob file. Returns the staged snapshot path, the staged
    /// count, and the captured attachment.
    pub(super) fn stage_image(
        &self,
        session: &Arc<LiveSession>,
        peer: &Peer,
        summary: &SessionSummary,
        preview: &Attachment,
        capture: impl FnOnce() -> std::result::Result<Attachment, RpcError>,
    ) -> std::result::Result<(String, usize, Attachment), RpcError> {
        let mut view = lock(&session.view);
        if !view.authority.route.is_native()
            || view.authority.route.generation != crate::peer_routes::initial_route_generation()
        {
            let mut error = RpcError::fenced(
                "stale_route",
                "The session route changed; refresh before submitting work",
                &view,
            );
            error.data["route_generation"] = json!(view.authority.route.generation);
            return Err(error);
        }
        self.member_session_publication(peer.member, summary, &["view_session", "attach_files"], || {
            let preview_key = preview.blob_path(&session.dir).to_string_lossy().into_owned();
            if let Some(error) = crate::authority::staged_cap_error(&view.authority.staged, &preview_key, preview) {
                return Err(error);
            }
            let attachment = capture()?;
            let key = attachment.blob_path(&session.dir).to_string_lossy().into_owned();
            // The capture closures re-derive the same identity from the
            // same in-memory bytes; re-check if one ever diverged.
            if attachment != *preview
                && let Some(error) = crate::authority::staged_cap_error(&view.authority.staged, &key, &attachment)
            {
                return Err(error);
            }
            if view.authority.staged.get(&key) != Some(&attachment) {
                let mut next = view.authority.clone();
                next.staged.insert(key.clone(), attachment.clone());
                next.persist(&session.writer, None)
                    .map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok((key, view.authority.staged.len(), attachment))
        })
    }

    /// Lay out one host-local image for an inline terminal preview. The
    /// path names a file on the gateway host, so only the private local
    /// client may call it, like `image.attach`; members, scoped grants and
    /// remote peers refuse again here. A file that is missing, oversized or
    /// not a readable image answers mode `off`, never a fabricated preview.
    pub(super) async fn native_image_render(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(
            params,
            &["path", "cols", "rows", "graphics", "terminal", "profile"],
            &["path", "cols", "rows"],
        )?;
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let raw = required_text(params, "path", "path required")?;
        let cols = render_dimension(params, "cols")?;
        let rows = render_dimension(params, "rows")?;
        if cols as u64 * rows as u64 > 262_144 {
            return Err(RpcError::invalid("cols and rows exceed the render limit"));
        }
        let graphics = match params.get("graphics") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(RpcError::invalid("graphics must be a boolean")),
        };
        let terminal = match params.get("terminal") {
            None | Some(Value::Null) => "unicode",
            Some(Value::String(value)) if matches!(value.as_str(), "kitty" | "unicode") => {
                value.as_str()
            }
            Some(_) => {
                return Err(RpcError::invalid(
                    "terminal must be kitty or unicode",
                ))
            }
        }
        .to_owned();
        let path = PathBuf::from(raw);
        blocking(move || Ok(render_image_layout(path, cols, rows, graphics, &terminal))).await
    }

    /// Upstream `image.generate`: draw one image through the active
    /// provider and hand the renderer a data URL. The substrate is the
    /// same Portal image call pet generation uses; a Portal provider
    /// carrying its own key is used as-is (key and model), and only a
    /// keyless Portal provider resolves through the sign-in (or the
    /// free-tier welcome credential) via `petgen::portal_config()`. A
    /// non-Portal active provider is called with its own configured
    /// model instead. `probe: true` answers availability alone and
    /// never generates (or renews credentials); availability is the
    /// same credential-presence derivation the generation attempt
    /// resolves through, free tier included, so probe and attempt
    /// agree. Provider failures answer a fixed error text — substrate
    /// detail (URLs, provider bodies) never reaches the caller.
    /// `image_data` is omitted when the generated bytes exceed
    /// `max_bytes`; see `over_cap_generate_result` for that shape.
    /// Private-local only, like `image.render`: generation spends the
    /// account's credits.
    pub(super) async fn native_image_generate(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(
            params,
            &["prompt", "aspect_ratio", "probe", "max_bytes", "profile", "profile_id"],
            &[],
        )?;
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let probe = match params.get("probe") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(RpcError::invalid("probe must be a boolean")),
        };
        let prompt = optional_string(params, "prompt")?.map(str::trim).unwrap_or_default();
        if prompt.len() > 256 * 1024 {
            return Err(RpcError::invalid("prompt exceeds 256 KiB"));
        }
        let aspect = image_aspect_ratio(params)?;
        let max_bytes = match params.get("max_bytes") {
            None | Some(Value::Null) => mercury_engine::MAX_ATTACHMENT_BYTES,
            Some(value) => value
                .as_u64()
                .filter(|value| *value > 0)
                .ok_or_else(|| RpcError::invalid("max_bytes must be a positive integer"))?,
        };
        let provider = lock(&self.provider).config.clone();
        let portal_provider = mercury_engine::portal::is_portal(&provider.base_url);
        // Availability without generating or touching the network: a
        // configured non-Portal provider, or — for Portal — the same
        // credential presence the generation attempt resolves through
        // (`portal::credential_available`: a sign-in or the free-tier
        // welcome credential), or a configured key used as-is.
        let configured = !provider.base_url.trim().is_empty()
            && !provider.model.trim().is_empty()
            && (portal_provider || !provider.api_key.trim().is_empty());
        let available = if portal_provider {
            portal_image_available(
                &provider,
                mercury_engine::portal::credential_available(),
            )
        } else {
            configured
        };
        let unavailable = if portal_provider {
            "Sign in to Nous Portal (Settings › Accounts) to generate images."
        } else {
            "No image provider is configured for generation."
        };
        if probe {
            return Ok(generate_result(
                available,
                None,
                None,
                None,
                (!available).then(|| unavailable.to_owned()),
            ));
        }
        if prompt.is_empty() {
            return Ok(generate_result(
                available,
                Some(false),
                None,
                None,
                Some("prompt required".to_owned()),
            ));
        }
        // Resolve this attempt's endpoint. A Portal provider with its
        // own key is used as-is; only a keyless Portal provider goes
        // through the sign-in resolver. When that resolver fails, the
        // answer's availability follows the resolver outcome of this
        // attempt (credential presence), not a hardcoded false: a
        // credential that is present but would not resolve reports
        // available with the fixed provider-failure text, and only a
        // missing credential reports the sign-in text unavailable.
        let (config, attempt_available) = if portal_provider {
            match configured_portal_image_config(&provider, portal_provider) {
                Some(config) => (config, true),
                None => match mercury_engine::petgen::portal_config().await {
                    Ok(config) => (config, true),
                    Err(_) => {
                        let resolved = mercury_engine::portal::credential_available();
                        let error = if resolved {
                            "The image provider failed to generate an image".to_owned()
                        } else {
                            unavailable.to_owned()
                        };
                        return Ok(generate_result(
                            resolved,
                            Some(false),
                            None,
                            None,
                            Some(error),
                        ));
                    }
                },
            }
        } else if !configured {
            return Ok(generate_result(
                false,
                Some(false),
                None,
                None,
                Some(unavailable.to_owned()),
            ));
        } else {
            (provider, true)
        };
        let prompt = match &aspect {
            Some(aspect) => format!("{prompt} (aspect ratio: {aspect})"),
            None => prompt.to_owned(),
        };
        // The substrate streams remote bytes under a hard cap fixed at
        // the substrate attachment maximum: the caller's `max_bytes`
        // never raises it (a huge caller value must not turn into an
        // unbounded buffer), and it only governs the shape decision
        // below — whether inline bytes come back or the link alone
        // answers. Excess over the substrate cap is a substrate
        // error, mapped to the fixed failure text like every other
        // provider failure (no URL or provider body echoes).
        let cap = mercury_engine::MAX_ATTACHMENT_BYTES;
        let linked = mercury_engine::petgen::generate_image_linked_capped(
            &config,
            &config.model,
            &prompt,
            None,
            cap,
        )
        .await;
        let (url, bytes) = match linked {
            Ok(pair) => pair,
            Err(_) => {
                return Ok(generate_result(
                    attempt_available,
                    Some(false),
                    None,
                    None,
                    Some("The image provider failed to generate an image".to_owned()),
                ));
            }
        };
        let media = match Attachment::validate_bytes("image", &bytes) {
            Ok(media) if media.starts_with("image/") => media,
            _ => {
                return Ok(generate_result(
                    attempt_available,
                    Some(false),
                    None,
                    None,
                    Some("The image model returned an unreadable image".to_owned()),
                ));
            }
        };
        if bytes.len() as u64 > max_bytes {
            return Ok(over_cap_generate_result(url));
        }
        let image_data = format!("data:{media};base64,{}", STANDARD.encode(&bytes));
        Ok(generate_result(
            attempt_available,
            Some(true),
            url,
            Some(image_data),
            None,
        ))
    }

    /// Upstream `image.attach_bytes`: queue an image uploaded as base64
    /// (remote client); the reply mirrors `image.attach`.
    /// `content_base64` (or the `data` alias) carries the bytes;
    /// `filename` / `ext` only hint the extension — magic bytes decide the
    /// stored media type, and non-image content refuses.
    pub(super) async fn native_image_attach_bytes(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(
            params,
            &["session_id", "profile", "content_base64", "data", "filename", "ext"],
            &["session_id"],
        )?;
        let raw = [optional_string(params, "content_base64")?, optional_string(params, "data")?]
            .into_iter()
            .flatten()
            .find(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid("content_base64 required"))?;
        let data = decode_image_base64(&raw)?;
        let filename = optional_string(params, "filename")?.unwrap_or("").to_owned();
        let ext_hint = optional_string(params, "ext")?
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let ext_hint = if ext_hint.is_empty() || ext_hint.starts_with('.') {
            ext_hint
        } else {
            format!(".{ext_hint}")
        };
        let hint_name = if !filename.trim().is_empty() {
            filename.clone()
        } else if !ext_hint.is_empty() {
            format!("x{ext_hint}")
        } else {
            String::new()
        };
        let ext = sniff_image_ext(&data, &hint_name);
        if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(RpcError::invalid("unsupported image extension"));
        }
        let name = if !filename.trim().is_empty() {
            sanitize_image_name(&filename)
        } else if !ext_hint.is_empty() {
            format!("image{ext_hint}")
        } else {
            format!("image{ext}")
        };
        let media = Attachment::validate_bytes(&name, &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        if !media.starts_with("image/") {
            return Err(RpcError::invalid(format!("unsupported image: {name}")));
        }
        // Content-type honesty: a filename/`ext` hint that declares a
        // different image type than the magic bytes prove is refused,
        // never stored under a lying name.
        if let Some(declared_ext) = extension_of(&hint_name)
            && extension_media(&declared_ext) != Some(media)
        {
            return Err(RpcError::invalid(format!(
                "declared image type does not match the image content: {name}"
            )));
        }
        // A data-URL wrapper's declared type must equal the magic-byte
        // type too, exactly like the OpenAI adapter checks.
        if let Some(declared) = data_url_declared_media(&raw)
            && declared != media
        {
            return Err(RpcError::invalid(format!(
                "declared image type does not match the image content: {name}"
            )));
        }
        let preview = Attachment::preview_bytes(name.clone(), &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let session = self.attached(params, peer).await?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let (path, count, _) = self.stage_image(&session, peer, &summary, &preview, || {
            Attachment::capture_bytes(&session.dir, name.clone(), &data)
                .map_err(|e| RpcError::invalid(e.to_string()))
        })?;
        Ok(attached_image_result(
            &path,
            &name,
            count,
            &data,
            &[
                ("remainder", json!("")),
                ("text", json!(format!("[User attached image: {name}]"))),
                ("bytes", json!(data.len())),
            ],
        ))
    }

    /// Upstream `image.attach`: queue a gateway-visible image file for the
    /// next turn. The path names a file on this host, so only a
    /// local-native peer may ask — classified native-only like
    /// `kanban.run` and refused again here for members, scoped grants, and
    /// remote peers. Mercury stages a snapshot copy (like `file.attach`),
    /// so the reply `path` is the staged snapshot, not the host path.
    pub(super) async fn native_image_attach(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "path"], &["session_id", "path"])?;
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let raw = required_text(params, "path", "path required")?;
        let source = Path::new(&raw);
        if !source.is_file() {
            return Err(RpcError::invalid(format!("image not found: {raw}")));
        }
        let file_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let ext = extension_of(&file_name).unwrap_or_default();
        if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(RpcError::invalid(format!("unsupported image: {file_name}")));
        }
        let session = self.attached(params, peer).await?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        // Read and validate the host file in memory before any blob
        // write, so the extension-versus-magic check and the staged caps
        // both run ahead of capture.
        let opened = std::fs::File::open(source)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let data = Attachment::read_validated(&file_name, opened)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let media = Attachment::validate_bytes(&file_name, &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        if !media.starts_with("image/") {
            return Err(RpcError::invalid(format!(
                "unsupported image: {file_name}"
            )));
        }
        if extension_media(&ext) != Some(media) {
            return Err(RpcError::invalid(format!(
                "declared image type does not match the image content: {file_name}"
            )));
        }
        let preview = Attachment::preview_bytes(file_name.clone(), &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let (path, count, attachment) = self.stage_image(&session, peer, &summary, &preview, || {
            Attachment::capture_bytes(&session.dir, file_name.clone(), &data)
                .map_err(|e| RpcError::invalid(e.to_string()))
        })?;
        let name = attachment.name.clone();
        Ok(attached_image_result(
            &path,
            &name,
            count,
            &data,
            &[
                ("remainder", json!("")),
                ("text", json!(format!("[User attached image: {name}]"))),
            ],
        ))
    }

    /// Upstream `image.detach`: drop a queued image before the turn is
    /// sent. `path` is the staged snapshot path the attach reply returned;
    /// an unmatched path answers `detached: false`, never an error.
    pub(super) async fn native_image_detach(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "path"], &["session_id", "path"])?;
        let raw = required_text(params, "path", "path required")?;
        let session = self.attached(params, peer).await?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let mut view = lock(&session.view);
        self.member_session_publication(peer.member, &summary, &["view_session", "attach_files"], || {
            let detached = view.authority.staged.contains_key(&raw);
            if detached {
                let mut next = view.authority.clone();
                next.staged.remove(&raw);
                next.persist(&session.writer, None)
                    .map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok(json!({
                "detached": detached,
                "count": view.authority.staged.len(),
            }))
        })
    }

    /// Upstream `input.detect_drop`: recognise a terminal file drop at the
    /// start of composer text. A non-image drop only yields the
    /// `[User attached file: …]` text to insert (nothing is read); an
    /// image drop is staged into the session exactly like `image.attach`
    /// — same local-native gate, validation, and staged snapshot — and
    /// reports the staged set's count. Relative paths resolve against
    /// the session's working directory. The local-native fence runs
    /// before any detection or probing (right after the session
    /// resolves): a non-local-native peer must not learn whether a host
    /// file exists or where it canonically lives, for image and
    /// non-image drops alike.
    pub(super) async fn native_detect_drop(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "text"], &["session_id"])?;
        let text = optional_string(params, "text")?.unwrap_or("").to_owned();
        let session = self.attached(params, peer).await?;
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let base = match lock(&session.settings).cwd.clone() {
            Some(cwd) => cwd,
            None => {
                let sid = lock(&session.summary).id.clone();
                self.library.workspace_for_session(&sid).ok().flatten()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| self.library.root().to_path_buf())
            }
        };
        let Some((path, is_image, remainder)) = detect_file_drop(&text, &base) else {
            return Ok(json!({"matched": false}));
        };
        if !is_image {
            let name = path.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            let mut inserted = format!("[User attached file: {}]", path.display());
            if !remainder.is_empty() {
                inserted.push('\n');
                inserted.push_str(&remainder);
            }
            return Ok(json!({
                "matched": true,
                "is_image": false,
                "path": path.display().to_string(),
                "name": name,
                "text": inserted,
            }));
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let ext = extension_of(&file_name).unwrap_or_default();
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let opened = std::fs::File::open(&path)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let data = Attachment::read_validated(&file_name, opened)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let media = Attachment::validate_bytes(&file_name, &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        if !media.starts_with("image/") {
            return Err(RpcError::invalid(format!(
                "unsupported image: {file_name}"
            )));
        }
        if extension_media(&ext) != Some(media) {
            return Err(RpcError::invalid(format!(
                "declared image type does not match the image content: {file_name}"
            )));
        }
        let preview = Attachment::preview_bytes(file_name.clone(), &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let (staged, count, attachment) = self.stage_image(&session, peer, &summary, &preview, || {
            Attachment::capture_bytes(&session.dir, file_name.clone(), &data)
                .map_err(|e| RpcError::invalid(e.to_string()))
        })?;
        let name = attachment.name.clone();
        let inserted = if remainder.is_empty() {
            format!("[User attached image: {name}]")
        } else {
            remainder
        };
        Ok(attached_image_result(
            &staged,
            &name,
            count,
            &data,
            &[
                ("matched", json!(true)),
                ("is_image", json!(true)),
                ("text", json!(inserted)),
            ],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    }

    #[test]
    fn base64_decode_strips_wrapper_and_whitespace_and_refuses_oversize_before_decoding() {
        let encoded = STANDARD.encode(png(2, 3));
        let wrapped = format!("data:image/png;base64,{} ", encoded);
        assert_eq!(decode_image_base64(&wrapped).unwrap(), png(2, 3));
        let spaced = format!("{} {}", &encoded[..4], &encoded[4..]);
        assert_eq!(decode_image_base64(&spaced).unwrap(), png(2, 3));
        assert_eq!(
            decode_image_base64("data:text/plain;base64,aGVsbG8=").unwrap_err().message,
            "data is not valid base64"
        );
        assert_eq!(
            decode_image_base64("!!!").unwrap_err().message,
            "data is not valid base64"
        );
        assert_eq!(decode_image_base64("").unwrap_err().message, "image is empty");
        let oversize = "A".repeat(4 * mercury_engine::MAX_ATTACHMENT_BYTES as usize / 3 + 8);
        let error = decode_image_base64(&oversize).unwrap_err();
        assert!(error.message.contains("image too large"), "{}", error.message);
    }

    #[test]
    fn base64_decode_refuses_all_padding_oversize_without_underflowing() {
        // Regression: an all-`=` payload longer than the cap made the
        // size estimate `len * 3 / 4 - padding` underflow (panic in
        // debug, wrap in release). It must refuse instead.
        let oversize = "=".repeat(4 * mercury_engine::MAX_ATTACHMENT_BYTES as usize / 3 + 8);
        let error = decode_image_base64(&oversize).unwrap_err();
        assert_eq!(error.message, "data is not valid base64");
        let wrapped = format!("data:image/png;base64,{oversize}");
        assert_eq!(decode_image_base64(&wrapped).unwrap_err().message, "data is not valid base64");
        // More than two padding characters refuse at any size; honest
        // padding still decodes.
        assert_eq!(decode_image_base64("aGVsbG8===").unwrap_err().message, "data is not valid base64");
        assert_eq!(decode_image_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(data_url_declared_media("data:image/PNG;base64,AA==").as_deref(), Some("image/png"));
        assert_eq!(data_url_declared_media("aGVsbG8="), None);
    }

    #[test]
    fn dimensions_parse_each_container_and_omit_unknown() {
        assert_eq!(image_dimensions(&png(2, 3)), Some((2, 3)));
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&5u16.to_le_bytes());
        gif.extend_from_slice(&7u16.to_le_bytes());
        assert_eq!(image_dimensions(&gif), Some((5, 7)));
        // SOI, APP0 (len 4), then SOF0 (len 8): height 9, width 11.
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x08, 0x08, 0x00,
            0x09, 0x00, 0x0b,
        ];
        assert_eq!(image_dimensions(&jpeg), Some((11, 9)));
        // VP8X extended header: chunk size, flags+reserved (4 bytes),
        // then canvas width-1 and height-1 as LE24 at offsets 24 and 27.
        let mut webp = b"RIFF\x00\x00\x00\x00WEBPVP8X".to_vec();
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(&599u32.to_le_bytes()[..3]);
        webp.extend_from_slice(&299u32.to_le_bytes()[..3]);
        assert_eq!(image_dimensions(&webp), Some((600, 300)));
        assert_eq!(image_dimensions(b"not an image"), None);
        let result = attached_image_result("/tmp/x", "x.png", 1, &png(2, 3), &[]);
        assert_eq!(result["token_estimate"], 85);
        let result = attached_image_result("/tmp/x", "x.png", 1, b"junk", &[]);
        assert!(result.get("width").is_none());
    }

    #[test]
    fn data_url_decode_accepts_only_honest_image_types() {
        let encoded = STANDARD.encode(png(2, 3));
        let part = decode_image_data_url(&format!("data:image/png;base64,{encoded}")).unwrap();
        assert_eq!(part.name, "image.png");
        assert_eq!(part.media_type, "image/png");
        assert_eq!(part.data, png(2, 3));
        // Declared type must equal the magic-byte type.
        assert_eq!(
            decode_image_data_url(&format!("data:image/jpeg;base64,{encoded}")).unwrap_err(),
            ImageDataError::TypeMismatch
        );
        // Non-image declared types and non-image content refuse alike.
        assert_eq!(
            decode_image_data_url("data:text/plain;base64,aGVsbG8=").unwrap_err(),
            ImageDataError::UnsupportedType
        );
        let text_b64 = STANDARD.encode(b"plain text, not an image");
        assert_eq!(
            decode_image_data_url(&format!("data:image/png;base64,{text_b64}")).unwrap_err(),
            ImageDataError::UnsupportedType
        );
        // Remote URLs refuse instead of being fetched; malformed data
        // URLs refuse as invalid. Neither echoes the payload.
        assert_eq!(
            decode_image_data_url("https://example.com/a.png").unwrap_err(),
            ImageDataError::RemoteUrl
        );
        assert_eq!(decode_image_data_url("data:x").unwrap_err(), ImageDataError::Invalid);
        let oversize = {
            let mut data = png(1, 1);
            data.resize(mercury_engine::MAX_ATTACHMENT_BYTES as usize + 1, 0);
            STANDARD.encode(&data)
        };
        let error = decode_image_data_url(&format!("data:image/png;base64,{oversize}")).unwrap_err();
        assert_eq!(error, ImageDataError::TooLarge);
        assert!(!error.message().contains(&oversize[..32]));
        assert!(!format!("{part:?}").contains(&encoded[..16]));
    }

    #[test]
    fn sniff_prefers_the_filename_hint_then_magic_then_png() {
        assert_eq!(sniff_image_ext(&png(1, 1), "photo.JPG"), ".jpg");
        assert_eq!(sniff_image_ext(&png(1, 1), ""), ".png");
        assert_eq!(sniff_image_ext(b"plain text", "notes"), ".png");
        assert_eq!(sanitize_image_name("/tmp/../evil.png"), "evil.png");
        assert_eq!(sanitize_image_name(".."), "attachment");
    }

    #[test]
    fn small_verbs_detect_drop_splits_and_resolves_paths() {
        assert_eq!(split_path_input("\"/a b/c.txt\" tail"), ("/a b/c.txt".into(), "tail".into()));
        assert_eq!(split_path_input("/a/b\\ c.txt tail"), ("/a/b c.txt".into(), "tail".into()));
        assert_eq!(split_path_input("'/a.txt'"), ("/a.txt".into(), "".into()));
        assert_eq!(split_path_input("\"/unterminated"), ("/unterminated".into(), "".into()));

        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("my dir");
        std::fs::create_dir_all(&spaced).unwrap();
        let note = spaced.join("note.txt");
        std::fs::write(&note, "x").unwrap();
        let canonical = std::fs::canonicalize(&note).unwrap();
        // Unquoted path containing spaces: the longest existing span wins.
        let hit = detect_file_drop(&format!("{} please read", note.display()), dir.path()).unwrap();
        assert_eq!(hit, (canonical.clone(), false, "please read".into()));
        // Quoted whole-input path.
        let hit = detect_file_drop(&format!("\"{}\" note", note.display()), dir.path()).unwrap();
        assert_eq!(hit.0, canonical);
        assert_eq!(hit.2, "note");
        // file:// URL with percent-encoding.
        let url = format!("file://{}", note.display().to_string().replace(' ', "%20"));
        let hit = detect_file_drop(&url, dir.path()).unwrap();
        assert_eq!(hit.0, canonical);
        // Relative token against the base directory.
        let hit = detect_file_drop("./note.txt rest", &spaced).unwrap();
        assert_eq!(hit.0, canonical);
        assert_eq!(hit.2, "rest");
        // Non-paths and missing files never match.
        assert!(detect_file_drop("just some words", dir.path()).is_none());
        assert!(detect_file_drop("/no/such/file.txt", dir.path()).is_none());
        assert!(detect_file_drop("   ", dir.path()).is_none());
        // Environment references inside a path token expand; unknown ones
        // stay literal and resolve to no file.
        // SAFETY: this test solely owns the MERCURY_DROP_TEST_FILE variable.
        unsafe { std::env::set_var("MERCURY_DROP_TEST_FILE", "note.txt") };
        let hit = detect_file_drop(&format!("{}/$MERCURY_DROP_TEST_FILE", spaced.display()), dir.path()).unwrap();
        assert_eq!(hit.0, canonical);
        assert!(detect_file_drop(&format!("{}/$MERCURY_DROP_TEST_UNSET", spaced.display()), dir.path()).is_none());
        // SAFETY: same sole ownership as the set above.
        unsafe { std::env::remove_var("MERCURY_DROP_TEST_FILE") };
        // A leading `$VAR`/`$HOME`-style reference starts a drop too (the
        // fence above keeps this local-native only); the variable expands
        // through the same path resolution as any other token.
        // SAFETY: this test solely owns the MERCURY_DROP_TEST_DIR variable.
        unsafe { std::env::set_var("MERCURY_DROP_TEST_DIR", spaced.display().to_string()) };
        let hit = detect_file_drop("$MERCURY_DROP_TEST_DIR/note.txt rest", dir.path()).unwrap();
        assert_eq!(hit, (canonical.clone(), false, "rest".into()));
        let hit = detect_file_drop("${MERCURY_DROP_TEST_DIR}/note.txt", dir.path()).unwrap();
        assert_eq!(hit.0, canonical);
        assert!(detect_file_drop("$MERCURY_DROP_TEST_UNSET/note.txt", dir.path()).is_none());
        // SAFETY: same sole ownership as the set above.
        unsafe { std::env::remove_var("MERCURY_DROP_TEST_DIR") };
    }
}
