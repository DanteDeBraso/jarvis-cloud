use axum::{
    Router,
    body::Bytes,
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use qrcode::{QrCode, types::Color};
use url::Url;

pub(super) fn router(address: &str) -> Result<Router, Box<dyn std::error::Error>> {
    let url = Url::parse(address.trim())?;
    let origin = url.origin().ascii_serialization();
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || origin.len() > 299
        || !origin
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b":./-[]".contains(&byte))
    {
        return Err("JARVIS_PUBLIC_ORIGIN must be a public HTTPS origin without a path".into());
    }

    let page = Bytes::from(include_str!("web/index.html").replace("{{origin}}", &origin));
    let qr = Bytes::from(qr_png(&origin)?);
    Ok(Router::new()
        .route(
            "/",
            get(move || {
                let page = page.clone();
                async move { asset("text/html; charset=utf-8", page) }
            }),
        )
        .route(
            "/connect/qr.png",
            get(move || {
                let qr = qr.clone();
                async move { asset("image/png", qr) }
            }),
        )
        .route(
            "/connect/style.css",
            get(|| async {
                asset(
                    "text/css; charset=utf-8",
                    Bytes::from_static(include_bytes!("web/style.css")),
                )
            }),
        )
        .route(
            "/connect/copy.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    Bytes::from_static(include_bytes!("web/copy.js")),
                )
            }),
        ))
}

fn asset(content_type: &'static str, content: Bytes) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        ],
        content,
    )
        .into_response()
}

fn qr_png(origin: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    const MODULE: usize = 8;
    const BORDER: usize = 4 * MODULE;
    let code = QrCode::new(origin.as_bytes())?;
    let width = code.width();
    let side = width * MODULE + 2 * BORDER;
    let mut pixels = vec![255; side * side];
    for (index, color) in code.to_colors().into_iter().enumerate() {
        if color == Color::Dark {
            let x = BORDER + (index % width) * MODULE;
            let y = BORDER + (index / width) * MODULE;
            for row in y..y + MODULE {
                let start = row * side + x;
                pixels[start..start + MODULE].fill(0);
            }
        }
    }
    let mut image = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut image, side as u32, side as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.write_header()?.write_image_data(&pixels)?;
    }
    Ok(image)
}
