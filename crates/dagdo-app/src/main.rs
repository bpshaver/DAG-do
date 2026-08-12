mod canvas;
mod cli;
mod feedback;
mod fixture;
mod integrations;
mod journal;
#[cfg(unix)]
mod ipc;
mod search;
mod seed;

use dioxus::prelude::*;

fn main() {
    let options = match cli::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(cli::BadUsage(message)) => {
            eprintln!("dagdo: {message}\n\n{}", cli::USAGE);
            std::process::exit(2);
        }
    };
    if options.help {
        print!("{}", cli::USAGE);
        return;
    }

    // Read any pipe before deciding whether to open a window at all.
    let piped = seed::read_stdin();

    // If a window is already up, that is where the tasks belong. Starting a
    // second process would give two disconnected graphs, which is never what
    // piping into a running app is meant to do.
    #[cfg(unix)]
    if let Some(text) = &piped
        && ipc::try_forward(text)
    {
        return;
    }

    #[cfg(unix)]
    ipc::claim();

    seed::install(seed::resolve(&options, piped.as_deref()));
    // Note there is nothing after this on macOS: Cocoa terminates the process
    // rather than unwinding, so `launch` never returns. The shutdown sync hangs
    // off a window-close handler instead — see `canvas`.
    dioxus::launch(App);

    #[cfg(unix)]
    ipc::release();
}

#[component]
fn App() -> Element {
    rsx! {
        canvas::Canvas {}
    }
}
