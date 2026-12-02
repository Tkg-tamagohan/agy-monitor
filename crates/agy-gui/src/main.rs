#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod fonts;
mod theme;
mod usage_view;

use agy_core::paths::GeminiPaths;
use eframe::egui;

use crate::app::{AgyMonitorApp, COMPACT_SIZE};
use crate::config::{
    MIN_NORMAL_SIZE, default_config_path, load_config_from_path, sanitize_window_pos,
    sanitize_window_size,
};

fn build_viewport_builder(cfg: &config::AppConfig) -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default().with_title("Antigravity Monitor");
    if cfg.compact_mode {
        viewport = viewport
            .with_inner_size(COMPACT_SIZE)
            .with_min_inner_size(COMPACT_SIZE);
    } else {
        let size = sanitize_window_size(cfg.normal_window_size);
        viewport = viewport
            .with_inner_size(size)
            .with_min_inner_size(MIN_NORMAL_SIZE);
    }
    if let Some(pos) = sanitize_window_pos(cfg.normal_window_pos) {
        viewport = viewport.with_position(pos);
    }
    if cfg.always_on_top {
        viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnTop);
    }
    viewport
}

fn main() -> eframe::Result<()> {
    let paths = GeminiPaths::discover().unwrap_or_else(|_| GeminiPaths::from_gemini_dir(".gemini"));
    let config_path = default_config_path();
    let loaded = config_path
        .as_deref()
        .map(load_config_from_path)
        .unwrap_or_default();

    let options = eframe::NativeOptions {
        viewport: build_viewport_builder(&loaded.config),
        ..Default::default()
    };

    eframe::run_native(
        "Antigravity Monitor",
        options,
        Box::new(move |cc| Ok(Box::new(AgyMonitorApp::new(cc, paths, config_path, loaded)))),
    )
}
