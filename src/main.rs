use anyhow::Result;
use rs_approuter::{from_env, protect};
use tokio::signal::unix::{SignalKind, signal};

#[tokio::main]
async fn main() -> Result<()> {
    let app = protect(from_env()?)?;
    let port = std::env::var("PORT").unwrap_or("5000".into());
    let host = std::env::var("BIND_ADDRESS").unwrap_or("0.0.0.0".into());
    let listener = tokio::net::TcpListener::bind((host.as_str(), port.parse::<u16>()?)).await?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    eprintln!("Rust approuter listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! { _=term.recv()=>{},_=interrupt.recv()=>{} }
        })
        .await?;
    Ok(())
}
