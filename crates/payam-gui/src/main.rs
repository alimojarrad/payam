mod containers;
mod folders;
mod keyring;
mod location;
mod pane;
mod prompts;
mod resources;
mod settings;
mod terminals;
mod transfers;
mod window;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use adw::prelude::*;
use clap::Parser;

const APP_ID: &str = "io.github.alimojarrad.Payam";

/// Transfer files over SSH.
#[derive(Parser)]
#[command(name = "payam", version)]
struct Cli {
    /// Use this SSH configuration file
    #[arg(short = 'F', long, value_name = "FILE")]
    ssh_config: Option<PathBuf>,

    /// Connect to this host right away
    host: Option<String>,
}

fn main() -> ExitCode {
    // ssh starts this program again to ask for a password.
    if let Some(code) = payam_core::run_prompt_helper() {
        return code;
    }
    let cli = Cli::parse();
    gtk::gio::resources_register_include!("payam.gresource").expect("the icons are built in");

    // Network and disk work runs here, so that the window never freezes.
    let runtime = tokio::runtime::Runtime::new().expect("threads can be started");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| add_style());
    let handle = runtime.handle().clone();
    app.connect_activate(move |app| {
        window::open(
            app,
            handle.clone(),
            cli.ssh_config.clone(),
            cli.host.as_deref(),
        );
    });
    let code = app.run_with_args::<&str>(&[]);

    // Gives a login that is still open the time to close.
    runtime.shutdown_timeout(Duration::from_secs(2));
    ExitCode::from(code.get())
}

fn add_style() {
    let style = gtk::CssProvider::new();
    style.load_from_string(include_str!("style.css"));
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &style,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}
