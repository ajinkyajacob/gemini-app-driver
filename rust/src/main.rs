#[tokio::main]
async fn main() {
    match gemini_app_driver::cli::run_cli().await {
        Ok(code) => {
            if code != 0 {
                std::process::exit(code);
            }
        }
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}
