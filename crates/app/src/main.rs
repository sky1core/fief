#[cfg(target_os = "macos")]
mod cli;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !args.is_empty() {
        #[cfg(target_os = "macos")]
        std::process::exit(cli::run(&args));
        #[cfg(not(target_os = "macos"))]
        {
            eprintln!("Fief: the application takes no command-line arguments");
            std::process::exit(2);
        }
    }
    fief_app::bootstrap::run();
}
