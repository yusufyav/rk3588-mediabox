//! `mediabox-media-worker`: the command line, then the server until a stop.

use clap::Parser;
use mediabox_media_worker::api::MediaCore;
use mediabox_media_worker::config::Arguments;
use mediabox_media_worker::subtitles::opensubtitles;
use mediabox_media_worker::subtitles::runner;
use mediabox_media_worker::{log, server};
use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    // The subtitle engine is this binary too, started by the worker with an
    // internal first argument; it never reaches the command line below.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(runner::SUBCOMMAND)) {
        return runner::main();
    }
    // First, while this is the only thread: the provider credentials are
    // read and taken out of the environment (`consume_startup_environment`
    // checks that there is one thread before it changes anything). The
    // runtime, the gateway and every other thread start after this.
    let credentials = opensubtitles::consume_startup_environment();
    let arguments = Arguments::parse();
    let level = log::Level::from_name(&arguments.log_level);
    let environment = std::env::var("MEDIABOX_TORRENT_NETWORK_STATUS").ok();
    let (listen, mut config) = match arguments.into_config(environment) {
        Ok(parsed) => parsed,
        Err(message) => {
            // argparse's `parser.error`: the message and exit status 2.
            eprintln!("mediabox-media-worker: error: {message}");
            return ExitCode::from(2);
        }
    };
    log::set_level(level);
    config.opensubtitles = Some(credentials);

    let core = match MediaCore::new(config) {
        Ok(core) => Arc::new(core),
        Err(message) => {
            eprintln!("mediabox-media-worker: {message}");
            return ExitCode::FAILURE;
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(32)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("mediabox-media-worker: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async move {
        let listener = match server::bind(&listen) {
            Ok(listener) => listener,
            Err(message) => {
                eprintln!(
                    "mediabox-media-worker: cannot listen on {}:{}: {message}",
                    listen.address, listen.port
                );
                return ExitCode::FAILURE;
            }
        };
        log::info(
            "media.server",
            &format!("media core listening on {}:{}", listen.address, listen.port),
        );
        match server::run(listener, core, server::termination()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        }
    });
    // The server waits for admitted blocking work to finish before returning.
    drop(runtime);
    result
}
