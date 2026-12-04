fn main() {
    if let Err(error) = fief_host::server::run_default() {
        eprintln!("fief-host: {error}");
        std::process::exit(1);
    }
}
