use std::{env, path::PathBuf};

use jarvis_cloud::{NetworkConfig, Registration, netbird, router};

mod web;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()?
        .block_on(serve())
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    if env::args().nth(1).as_deref() == Some("--netbird-bridge") {
        return netbird::serve_bridge(shutdown()).await;
    }
    let address = env::var("JARVIS_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let path = PathBuf::from(env::var("JARVIS_DB").unwrap_or_else(|_| "jarvis.sqlite3".into()));
    let registration = match env::var("JARVIS_REGISTRATION").as_deref() {
        Ok("open") => Registration::Open,
        Ok("invite") => {
            let invite = env::var("JARVIS_INVITE_CODE")?;
            if invite.len() < 16 {
                return Err("JARVIS_INVITE_CODE must contain at least 16 bytes".into());
            }
            Registration::Invite(invite)
        }
        Ok("closed") | Err(env::VarError::NotPresent) => Registration::Closed,
        _ => return Err("JARVIS_REGISTRATION must be open, invite, or closed".into()),
    };
    let t3_origins = env::var("JARVIS_T3_ORIGINS").unwrap_or_default();
    let web_origins = env::var("JARVIS_WEB_ORIGINS").unwrap_or_default();
    let setup_code = env::var("JARVIS_ADMIN_SETUP_CODE")
        .ok()
        .filter(|value| !value.is_empty());
    let socket = env::var_os("JARVIS_NETBIRD_SOCKET")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let credential_origin = env::var("JARVIS_CREDENTIAL_ORIGIN")
        .ok()
        .filter(|value| !value.is_empty());
    let public_origin = env::var("JARVIS_PUBLIC_ORIGIN")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let google_client_id = env::var("JARVIS_GOOGLE_CLIENT_ID")
        .ok()
        .filter(|value| !value.is_empty());
    let mut app = router(
        &path,
        registration,
        NetworkConfig {
            t3_origins: &t3_origins,
            admin_setup_code: setup_code.as_deref(),
            netbird_socket: socket.as_deref(),
            credential_origin: credential_origin.as_deref(),
            public_origin: public_origin.as_deref(),
            google_client_id: google_client_id.as_deref(),
            web_origins: &web_origins,
            openai_origin: None,
        },
    )?;
    if let Some(origin) = public_origin {
        app = app.merge(web::router(&origin)?);
    }
    let listener = tokio::net::TcpListener::bind(&address).await?;
    eprintln!("Jarvis Cloud listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => tokio::select! {
                _ = term.recv() => {},
                _ = tokio::signal::ctrl_c() => {},
            },
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
