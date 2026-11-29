fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "--git-worker") {
        let path = args.next();
        let limit = args.next().and_then(|s| s.to_str()?.parse().ok());
        let result = path
            .zip(limit)
            .filter(|_| args.next().is_none())
            .is_some_and(|(path, limit)| {
                devatlas::git::worker_main(std::path::Path::new(&path), limit).is_ok()
            });
        std::process::exit(if result { 0 } else { 1 });
    }
    if std::env::args_os().skip(1).any(|arg| arg != "--foreground") {
        eprintln!("Usage: devatlasd [--foreground]");
        std::process::exit(2);
    }
    if let Err(err) = devatlas::ipc::Locations::from_env().and_then(devatlas::service::serve) {
        eprintln!("DevAtlas daemon startup failed: {err}");
        std::process::exit(1);
    }
}
