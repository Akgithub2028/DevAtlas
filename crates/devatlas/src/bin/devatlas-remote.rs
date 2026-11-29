use devatlas::{ipc::Locations, remote};

fn main() -> std::process::ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let result = Locations::from_env().and_then(|locations| {
        match args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["serve", "--stdio"] => remote::serve_stdio(&locations, None),
            ["serve", "--stdio", "--root", root] => remote::serve_stdio(&locations, Some(root)),
            ["share", root] => remote::set_share(&locations, root, true),
            ["unshare", root] => remote::set_share(&locations, root, false),
            _ => Err(std::io::Error::other(
                "usage: devatlas-remote serve --stdio [--root ROOT_ID] | share ROOT_ID | unshare ROOT_ID",
            )),
        }
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("DevAtlas remote: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
