use std::process::ExitCode;

use waldo_mcp::{ImagePresentation, McpServer};
use waldo_settings::{Settings, StandingPermissions};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("waldo-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let settings = Settings::load()?;
    let server = McpServer::with_image_presentation(
        settings.socket_path()?,
        ImagePresentation::from_settings(&settings)?,
    )
    .with_standing_permissions(StandingPermissions::from_environment());
    server.run(tokio::io::stdin(), tokio::io::stdout()).await?;
    Ok(())
}
