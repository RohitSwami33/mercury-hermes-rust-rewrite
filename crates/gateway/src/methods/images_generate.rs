//! Upstream `image.generate` / `image.render`: draw one image through
//! the active provider (or the Portal sign-in) and lay out one host-local
//! image for an inline terminal preview. Both verbs are private-local
//! only: generation spends the account's image credits and render names
//! a file on the gateway host, so members, scoped grants and remote peers
//! refuse again in the handlers after the dispatch gate.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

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
}
