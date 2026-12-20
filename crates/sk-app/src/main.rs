//! Silberkorn: a raw developer and image manager.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod activity;
mod ai_models;
mod app;
mod auto_tools;
#[cfg(test)]
mod app_tests;
mod browser;
mod card_watch;
mod chrome;
mod clipboard;
mod commands;
mod compare;
mod content;
mod crop;
mod culling;
mod deletion;
mod dialog;
mod ai_products;
mod noise;
mod output;
mod target_tool;
mod depth;
mod develop_tools;
mod focus;
mod gpu;
mod gradients;
mod guard;
mod guides;
mod help;
mod help_sections;
mod history;
mod hot_folder;
mod import;
mod jobs;
mod layer_panel;
mod retouch_panel;
mod style_panel;
mod layer_target;
mod layers;
mod licenses;
mod local_bar;
mod levels;
mod library;
mod library_bar;
mod look;
mod look_worker;
mod merge;
mod metadata;
mod palette;
mod print_preview;
mod printer;
mod printing;
mod remove;
mod rename;
mod scopes;
mod session;
mod settings_window;
mod shortcut_editor;
mod side_column;
mod single_instance;
mod softproof;
mod splash;
mod stacks;
mod storage;
mod style_grid;
mod tour;
mod subject_worker;
mod theme;
mod thumb_queue;
mod tools;
mod undo;
mod update;
mod variants;
mod viewer_window;
mod widgets;
mod window_placement;
mod window_probe;
mod workers;

use std::path::PathBuf;

/// The system allocator, which notes in `panic.log` when memory runs out (Rust then aborts
/// without a panic, so nothing else would be left of it).
struct GuardedAlloc;

unsafe impl std::alloc::GlobalAlloc for GuardedAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let p = unsafe { std::alloc::System.alloc(layout) };
        if p.is_null() {
            guard::out_of_memory(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        let p = unsafe { std::alloc::System.alloc_zeroed(layout) };
        if p.is_null() {
            guard::out_of_memory(layout.size());
        }
        p
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
        if p.is_null() {
            guard::out_of_memory(new_size);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: GuardedAlloc = GuardedAlloc;

fn main() -> eframe::Result {
    guard::install_hook();
    // Warnings and errors also into silberkorn.log: the Windows release has no console. rawler
    // only with errors: it warns about its own lens database (Silberkorn uses Lensfun, see `sk_core::lensfun`) at
    // every decoding of a file whose lens it doesn't know.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,silberkorn=info,sk_core=info,sk_ai=info,wgpu_core=error,wgpu_hal=error,naga=error,rawler=error"))
        .target(env_logger::Target::Pipe(guard::log_target()))
        .init();
    // Started as the process the networks run in (see `sk_ai::worker`).
    if std::env::args_os().nth(1).is_some_and(|a| a == sk_ai::worker::ARG) {
        sk_ai::worker::serve();
        return Ok(());
    }
    if let Ok(exe) = std::env::current_exe() {
        sk_ai::worker::set_command(exe, vec![sk_ai::worker::ARG.into()]);
    }
    // The argument is a folder to browse, or a session (its `.sksession` file or folder).
    let arg = std::env::args().nth(1).map(PathBuf::from);
    // One at a time: a second start hands its folder or session to the running one (not for
    // the screenshots of development, which run beside it).
    if std::env::var_os("SILBERKORN_SCREENSHOT").is_none() && !single_instance::claim(arg.as_deref()) {
        return Ok(());
    }
    if guard::mark_running() {
        log::warn!("Die letzte Sitzung wurde nicht normal beendet");
    }
    let fallback_start = guard::check_gpu_failed();
    let is_session = arg.as_ref().is_some_and(|p| sk_core::session::is_session_file(p) || (p.is_dir() && sk_core::session::find_session_file(p).is_some()));
    let (folder, session) = if is_session { (None, arg) } else { (arg, None) };

    let run = |renderer: eframe::Renderer| {
        let (folder, session) = (folder.clone(), session.clone());
        let mut options = eframe::NativeOptions {
            renderer,
            viewport: egui::ViewportBuilder::default()
                .with_title("Silberkorn")
                .with_inner_size([1500.0, 950.0])
                .with_min_inner_size([900.0, 600.0])
                // Maximized, with the size above when restored; debug screenshots keep that size.
                .with_maximized(std::env::var_os("SILBERKORN_SCREENSHOT").is_none())
                // The app draws its own title bar with the menus (see `chrome::title_bar`).
                .with_decorations(false)
                .with_icon(app_icon()),
            ..Default::default()
        };
        // The window's adapter is chosen like the pipeline's (see `sk_core::gpu::rank`), not by
        // wgpu's power preference, which would take Intel's crashing Vulkan driver on Windows.
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
            setup.native_adapter_selector = Some(std::sync::Arc::new(|adapters, surface| {
                adapters
                    .iter()
                    .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
                    // The first of equally ranked ones, as in the pipeline.
                    .min_by_key(|a| std::cmp::Reverse(sk_core::gpu::rank(&a.get_info())))
                    .cloned()
                    .ok_or_else(|| "keine Grafikkarte für das Fenster".to_string())
            }));
        }
        eframe::run_native("Silberkorn", options, Box::new(move |cc| {
            log_renderer(cc);
            let opengl = cc.gl.is_some() || cc.wgpu_render_state.as_ref().is_some_and(|rs| rs.adapter.get_info().backend == eframe::wgpu::Backend::Gl);
            window_placement::decide_drop_caption(opengl);
            if let Some(rs) = &cc.wgpu_render_state {
                // wgpu's default handler panics, which would end the app on any error in drawing.
                rs.device.on_uncaptured_error(std::sync::Arc::new(|e| log::error!("Grafikkarte der Anzeige: {e}")));
                rs.device.set_device_lost_callback(|reason, message| {
                    if reason == eframe::wgpu::DeviceLostReason::Unknown {
                        log::warn!("Grafikgerät der Anzeige verloren: {message}");
                        guard::set_display_lost();
                    }
                });
            }
            let opts = app::AppOptions { start_folder: folder, session, ..Default::default() };
            Ok(Box::new(app::App::new(&cc.egui_ctx, opts)))
        }))
    };

    let started = std::time::Instant::now();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // wgpu is the primary renderer; fall back to OpenGL if no suitable GPU adapter is available.
        let prefer_glow = std::env::var("SILBERKORN_RENDERER").is_ok_and(|v| v.eq_ignore_ascii_case("glow"));
        if prefer_glow {
            return run(eframe::Renderer::Glow);
        }
        run(eframe::Renderer::Wgpu).or_else(|e| {
            log::warn!("wgpu nicht verfügbar ({e}), verwende OpenGL");
            run(eframe::Renderer::Glow)
        })
    }));
    let early = started.elapsed() <= std::time::Duration::from_secs(30);
    match result {
        Ok(result) => result,
        // The window's device is gone (see `guard::set_display_lost`): start anew. Right after
        // starting that would only repeat itself, so then once more with development on the
        // processor; if the device is lost even so, the app ends.
        Err(_) if guard::display_lost() && (!early || !fallback_start) => {
            if early {
                log::warn!("Grafikkarte kurz nach dem Start ausgefallen: Entwicklung ab jetzt auf dem Prozessor");
                guard::mark_gpu_failed();
            }
            log::warn!("Silberkorn startet neu");
            guard::mark_clean_exit();
            // The new process becomes the instance.
            single_instance::release();
            if let Err(e) = std::process::Command::new(std::env::current_exe().unwrap_or_default()).args(std::env::args_os().skip(1)).spawn() {
                log::error!("Neustart fehlgeschlagen: {e}");
            }
            Ok(())
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Writes to the log what the window is drawn with, for problems that only some machines show.
fn log_renderer(cc: &eframe::CreationContext) {
    if let Some(rs) = &cc.wgpu_render_state {
        let i = rs.adapter.get_info();
        log::info!("Anzeige: wgpu, {} ({:?}, Treiber {} {})", i.name, i.backend, i.driver, i.driver_info);
    } else if let Some(gl) = &cc.gl {
        use eframe::glow::HasContext;
        // SAFETY: plain queries on the current context.
        let (renderer, version) = unsafe { (gl.get_parameter_string(eframe::glow::RENDERER), gl.get_parameter_string(eframe::glow::VERSION)) };
        log::info!("Anzeige: OpenGL, {renderer} ({version})");
    }
}

#[cfg(test)]
mod tests {
    /// Every non-Latin symbol used in the UI sources must exist in egui's bundled fonts,
    /// otherwise it renders as an empty box.
    #[test]
    fn ui_symbols_have_glyphs() {
        // Every source file of the app (a missing one hid the dot of the status pills).
        let sources = [
            include_str!("activity.rs"),
            include_str!("ai_models.rs"),
            include_str!("ai_products.rs"),
            include_str!("app.rs"),
            include_str!("auto_tools.rs"),
            include_str!("browser.rs"),
            include_str!("card_watch.rs"),
            include_str!("chrome.rs"),
            include_str!("clipboard.rs"),
            include_str!("commands.rs"),
            include_str!("compare.rs"),
            include_str!("crop.rs"),
            include_str!("culling.rs"),
            include_str!("deletion.rs"),
            include_str!("depth.rs"),
            include_str!("develop_tools.rs"),
            include_str!("dialog.rs"),
            include_str!("focus.rs"),
            include_str!("gpu.rs"),
            include_str!("gradients.rs"),
            include_str!("guard.rs"),
            include_str!("guides.rs"),
            include_str!("help.rs"),
            include_str!("help_sections.rs"),
            include_str!("history.rs"),
            include_str!("hot_folder.rs"),
            include_str!("import.rs"),
            include_str!("jobs.rs"),
            include_str!("layer_target.rs"),
            include_str!("layers.rs"),
            include_str!("levels.rs"),
            include_str!("library.rs"),
            include_str!("licenses.rs"),
            include_str!("look.rs"),
            include_str!("look_worker.rs"),
            include_str!("main.rs"),
            include_str!("merge.rs"),
            include_str!("noise.rs"),
            include_str!("palette.rs"),
            include_str!("print_preview.rs"),
            include_str!("remove.rs"),
            include_str!("rename.rs"),
            include_str!("session.rs"),
            include_str!("shortcut_editor.rs"),
            include_str!("side_column.rs"),
            include_str!("single_instance.rs"),
            include_str!("softproof.rs"),
            include_str!("splash.rs"),
            include_str!("stacks.rs"),
            include_str!("style_grid.rs"),
            include_str!("subject_worker.rs"),
            include_str!("target_tool.rs"),
            include_str!("theme.rs"),
            include_str!("thumb_queue.rs"),
            include_str!("tools.rs"),
            include_str!("tour.rs"),
            include_str!("undo.rs"),
            include_str!("update.rs"),
            include_str!("variants.rs"),
            include_str!("viewer_window.rs"),
            include_str!("widgets.rs"),
            include_str!("window_placement.rs"),
            include_str!("workers.rs"),
        ];
        // The manual as it is shown (see `help::screen_symbols`).
        let manual: Vec<String> = crate::help::CHAPTERS.iter().map(|c| crate::help::screen_symbols(&c.source())).collect();
        let sources: Vec<&str> = sources.into_iter().chain(manual.iter().map(String::as_str)).collect();
        let ctx = egui::Context::default();
        crate::theme::install(&ctx);
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        let font = egui::FontId::proportional(14.0);
        // A missing glyph is rendered with the replacement character '◻' (same atlas region).
        let uv = |c: char| {
            ctx.fonts_mut(|f| {
                let galley = f.layout_no_wrap(c.to_string(), font.clone(), egui::Color32::WHITE);
                galley.rows[0].row.glyphs[0].uv_rect
            })
        };
        let replacement = uv('◻');
        let mut missing: Vec<char> = sources
            .iter()
            .flat_map(|s| s.chars())
            .filter(|c| (*c as u32) >= 0x2000 && !matches!(c, '–' | '—' | '„' | '“' | '”' | '…' | '’' | '×' | '◻'))
            .filter(|c| uv(*c) == replacement)
            .collect();
        missing.sort();
        missing.dedup();
        assert!(missing.is_empty(), "Fehlende Glyphen: {missing:?}");
    }
}

/// The window's icon (taskbar, window switcher), from `assets/icon.svg` (see `build.rs`).
fn app_icon() -> std::sync::Arc<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../assets/icon-256.png")).map(|i| i.to_rgba8()).unwrap_or_default();
    std::sync::Arc::new(egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() })
}
