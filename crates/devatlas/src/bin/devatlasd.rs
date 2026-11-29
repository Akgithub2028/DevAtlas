fn main() {
    if std::env::args_os().skip(1).any(|arg| arg != "--foreground") {
        eprintln!("Usage: devatlasd [--foreground]");
        std::process::exit(2);
    }
    if let Err(err) = devatlas::ipc::Locations::from_env().and_then(devatlas::service::serve) {
        eprintln!("DevAtlas daemon startup failed: {err}");
        std::process::exit(1);
    }
}
