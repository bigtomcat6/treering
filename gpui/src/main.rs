//! Read-only GPUI browser for a real Git repository.
//!
//! Usage: `cargo run --release -- <repo path>`
//!
//! Core discovery and graph reads happen on named background workers; the GPUI
//! main thread only receives finished values and paints the visible window.

use std::path::PathBuf;

use treering::jobs::Jobs;
use treering::perf_trace;
use treering::view::{WINDOW_HEIGHT, WINDOW_TITLE, WINDOW_WIDTH, WindowView};
use gpui::{AppContext, Application, Bounds, WindowBounds, WindowOptions};

fn main() {
    perf_trace::install();
    let repo_path = match std::env::args().nth(1) {
        Some(path) => PathBuf::from(path),
        None => {
            eprintln!("usage: treering <repo path>");
            std::process::exit(2);
        }
    };
    if !repo_path.exists() {
        eprintln!("path does not exist: {}", repo_path.display());
        std::process::exit(2);
    }

    let jobs = Jobs::default();
    let app_jobs = jobs.clone();
    Application::new().run(move |cx| {
        let bounds = Bounds::centered(
            None,
            gpui::size(gpui::px(WINDOW_WIDTH), gpui::px(WINDOW_HEIGHT)),
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: true,
            show: true,
            // The slice is a fixed 680px graph because the window cannot be resized.
            is_resizable: false,
            ..Default::default()
        };
        let repo = repo_path.clone();
        let window_jobs = app_jobs.clone();
        let _window = cx
            .open_window(options, move |window, cx| {
                window.set_window_title(WINDOW_TITLE);
                cx.new(|cx| WindowView::new(repo, window_jobs, window, cx))
            })
            .expect("open window");

        // macOS stays alive after the last close. Wait without blocking its
        // event loop; don't terminate the process before workers have drained.
        let close_jobs = app_jobs.clone();
        cx.on_window_closed(move |cx| {
            if cx.windows().is_empty() {
                close_jobs.cancel();
                let jobs = close_jobs.clone();
                cx.spawn(async move |cx| {
                    jobs.wait().await;
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
            }
        })
        .detach();
        let quit_jobs = app_jobs.clone();
        cx.on_app_quit(move |_| {
            quit_jobs.cancel();
            let jobs = quit_jobs.clone();
            async move { jobs.wait().await }
        })
        .detach();

        // Benchmark runs must not steal focus from the host.
        if std::env::var_os("TREERING_PERF_TRACE").is_none() {
            cx.activate(true);
        }
    });
    // Linux can stop the native event loop on close before the async waiter
    // finishes. Join after the loop returns, never in a UI callback.
    jobs.join_after_exit();
}
