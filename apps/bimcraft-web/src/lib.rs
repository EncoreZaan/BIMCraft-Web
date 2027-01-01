//! BIMCraft in a browser tab: the same `BimApp` window the desktop runs, on eframe's
//! WebRunner instead of a native window. Files are bytes, not paths: a project or IFC
//! file picked in the system's picker (Files / iCloud on an iPad) or dropped on the tab
//! is opened from memory, saving and exporting download the file's bytes, and the
//! project being worked on is kept in the browser's storage (IndexedDB) and restored
//! on the next start. No settings folder, no plugins, no updater, no Co-Work, no
//! PyAddins, no Revit reader.
//!
//! The page may ask for another start: `?model=empty` (a blank project, the kept one
//! forgotten), `?model=sample` (the sample house, the kept one forgotten),
//! `?model=start` (the start page over the sample), `?lang=fr` (else the browser's
//! language), `?backend=gl` or `?backend=webgpu` (else wgpu chooses: WebGPU where the
//! browser has it, WebGL2 where it has not).

#![cfg(target_arch = "wasm32")]

use bimcraft_core::engine::Session;
use bimcraft_core::sample::SAMPLE;
use bimcraft_ui_egui::lang::Lang;
use bimcraft_ui_egui::{BimApp, Status};
use wasm_bindgen::prelude::*;

/// What the page's address asks for, as `key=value` pairs.
fn asked() -> Vec<(String, String)> {
    let search = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
    search.trim_start_matches('?').split('&').filter_map(|pair| pair.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn ask<'a>(asked: &'a [(String, String)], key: &str) -> Option<&'a str> {
    asked.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// The interface's language: the address's, else the browser's, else English.
fn language(asked: &[(String, String)]) -> Lang {
    if let Some(code) = ask(asked, "lang") {
        if let Some(lang) = Lang::from_code(code) {
            return lang;
        }
    }
    web_sys::window().and_then(|w| w.navigator().language()).and_then(|code| Lang::from_code(&code)).unwrap_or_default()
}

#[wasm_bindgen(start)]
pub fn start() {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    // A panic in a browser is a frozen canvas and a console line nobody reads: say it where it shows.
    std::panic::set_hook(Box::new(|info| {
        web_sys::console::error_1(&format!("BIMCraft panicked: {info}").into());
    }));

    let asked = asked();
    let lang = language(&asked);
    let model_asked = ask(&asked, "model").map(str::to_string);
    let session_asked = ask(&asked, "session").map(str::to_string);
    let relay_asked = ask(&asked, "relay").map(|r| r.replace("%3A", ":").replace("%2F", "/"));
    let backend = ask(&asked, "backend").map(str::to_string);
    wasm_bindgen_futures::spawn_local(async move {
        let mut session = Session::new();
        let mut problem = None;
        let mut restored = None;
        match model_asked.as_deref() {
            Some("empty") => {
                bimcraft_ui_egui::web_files::forget_stored_project();
                if let Err(e) = session.execute("new", &serde_json::json!({"language": lang.project().code()})) {
                    problem = Some(e);
                }
            }
            Some("sample") | Some("start") => {
                if model_asked.as_deref() == Some("sample") {
                    bimcraft_ui_egui::web_files::forget_stored_project();
                }
                if let Err(e) = session.script(SAMPLE) {
                    problem = Some(e);
                }
            }
            // No start asked for: the project kept in the browser comes back, if there
            // is one; else the sample house.
            _ => match bimcraft_ui_egui::web_files::stored_project().await {
                Some((name, bytes)) => match session.open_bytes(&name, bytes) {
                    Ok(_) => restored = Some(name),
                    Err(e) => {
                        log::warn!("the kept project did not reopen: {e}");
                        if let Err(e) = session.script(SAMPLE) {
                            problem = Some(e);
                        }
                    }
                },
                None => {
                    if let Err(e) = session.script(SAMPLE) {
                        problem = Some(e);
                    }
                }
            },
        }
        session.start_here();
        let mut app = BimApp::new(session);
        if let Some(session) = &session_asked {
            app.cowork_join_link(session, relay_asked.as_deref().unwrap_or("wss://bimcraft-cowork-relay.encorezaan.workers.dev"));
        }
        app.lang = lang;
        app.own_title_bar = false;
        if model_asked.as_deref() == Some("start") {
            app.show_start_page();
        }
        if let Some(name) = restored {
            app.status = Status {
                text: if lang == Lang::French {
                    format!(
                        "Projet restauré depuis ce navigateur : {name}. Fichier > Nouveau pour repartir de zéro, ou enregistre-le pour le garder dans Fichiers."
                    )
                } else {
                    format!("Restored the project kept in this browser: {name}. File > New to start over, or save it to keep it in Files.")
                },
                error: false,
                folders: Vec::new(),
            };
        }
        if let Some(text) = problem {
            app.status = Status { text, error: true, folders: Vec::new() };
        }

        let mut web_options = eframe::WebOptions::default();
        // The buffers as big as the card has them, as the desktop asks: the 3D view draws models of any size.
        let mut setup = eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle();
        match backend.as_deref() {
            Some("gl") => setup.instance_descriptor.backends = eframe::wgpu::Backends::GL,
            Some("webgpu") => setup.instance_descriptor.backends = eframe::wgpu::Backends::BROWSER_WEBGPU,
            _ => {}
        }
        let asked_limits = std::sync::Arc::clone(&setup.device_descriptor);
        setup.device_descriptor = std::sync::Arc::new(move |adapter| {
            let mut descriptor = asked_limits(adapter);
            descriptor.required_limits = bimcraft_ui_egui::limits_for(adapter, descriptor.required_limits);
            descriptor.required_features = bimcraft_ui_egui::features_for(adapter, descriptor.required_features);
            descriptor
        });
        web_options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::CreateNew(setup);

        {
            let canvas = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id("bimcraft-canvas"))
                .and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok());
            let Some(canvas) = canvas else {
                web_sys::console::error_1(&"BIMCraft: no #bimcraft-canvas in the page".into());
                return;
            };
            let start = move |cc: &eframe::CreationContext| -> Result<Box<dyn eframe::App>, Box<dyn std::error::Error + Send + Sync>> {
                if let Some(state) = cc.wgpu_render_state.as_ref() {
                    let info = state.adapter.get_info();
                    log::info!("BIMCraft web: drawing on {} ({:?})", info.name, info.backend);
                    app.use_graphics_card(state);
                }
                Ok(Box::new(app))
            };
            if let Err(e) = eframe::WebRunner::new().start(canvas, web_options, Box::new(start)).await {
                web_sys::console::error_1(&format!("BIMCraft failed to start: {e:?}").into());
            }
        }
    });
}
