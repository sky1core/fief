fn main() {
    if std::env::args_os().len() > 1 {
        eprintln!("Fief: the application takes no command-line arguments");
        std::process::exit(2);
    }
    fief_app::bootstrap::run();
}
