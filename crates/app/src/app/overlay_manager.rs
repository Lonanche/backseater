//! Per-tab local OBS chat overlay sink and HTTP+WS server coordination.

use std::sync::Arc;

use gpui::Context;
use gpui::prelude::*;

use crate::{BackseaterApp, overlay, settings, settings_ui, tabs};

impl BackseaterApp {
    pub(crate) fn init_restored_overlays(&mut self, cx: &mut Context<Self>) {
        let any_enabled = self.tabs.iter().any(|t| t.config.overlay.enabled);
        if !any_enabled {
            return;
        }
        let mut tabs_dirty = false;
        for ix in 0..self.tabs.len() {
            if self.tabs[ix].config.overlay.enabled {
                tabs_dirty |= self.ensure_tab_overlay_slug(ix);
                self.sync_tab_overlay_sink(ix, cx);
            }
        }
        self.sync_overlay_server(cx);
        if tabs_dirty {
            self.persist(cx);
        }
    }

    pub(crate) fn ensure_tab_overlay_slug(&mut self, ix: usize) -> bool {
        let Some(current) = self.tabs.get(ix).map(|t| t.config.overlay.slug.clone()) else {
            return false;
        };
        let trimmed = current.trim();
        let collides = !trimmed.is_empty()
            && self
                .tabs
                .iter()
                .enumerate()
                .any(|(j, t)| j != ix && t.config.overlay.slug == trimmed);
        if trimmed.is_empty() || collides {
            loop {
                let candidate = bks_auth::random_token(12);
                if !self
                    .tabs
                    .iter()
                    .enumerate()
                    .any(|(j, t)| j != ix && t.config.overlay.slug == candidate)
                {
                    self.tabs[ix].config.overlay.slug = candidate;
                    return true;
                }
            }
        } else if trimmed.len() != current.len() {
            self.tabs[ix].config.overlay.slug = trimmed.to_string();
            true
        } else {
            false
        }
    }

    pub(crate) fn sync_overlay_server(&mut self, cx: &mut Context<Self>) {
        let any_enabled = self.tabs.iter().any(|t| t.config.overlay.enabled);
        let desired = if any_enabled {
            Some(overlay::ServerConfig {
                lan: self.settings.overlay_server.lan,
                port: self.settings.overlay_server.port.max(1024),
            })
        } else {
            None
        };
        let tx = self.overlay_status_tx.clone();
        self.overlay_server
            .sync(desired, Arc::clone(&self.overlay_hub), move || {
                let _ = tx.try_send(());
            });
        cx.emit(settings_ui::SettingsChanged);
    }

    pub(crate) fn sync_tab_overlay_sink(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        if !tab.config.overlay.enabled {
            let slug = tab.config.overlay.slug.clone();
            if !slug.is_empty() {
                self.overlay_hub.remove(&slug);
            }
            if let Some(tab) = self.tabs.get_mut(ix) {
                tab.overlay_sink = None;
            }
            return;
        }
        let cfg = tab.config.overlay.clone();
        if let Some(sink) = &tab.overlay_sink {
            sink.update(cx, |s, _| s.update_config(cfg));
        } else {
            let channel = tab.view.read(cx).channel();
            let hub = Arc::clone(&self.overlay_hub);
            let sink = cx.new(|cx| overlay::OverlaySink::new(&channel, cfg, hub, cx));
            if let Some(tab) = self.tabs.get_mut(ix) {
                tab.overlay_sink = Some(sink);
            }
        }
    }

    pub(crate) fn overlay_server_status(&self) -> overlay::ServerStatus {
        self.overlay_server.status()
    }

    pub(crate) fn overlay_url_for_tab(&self, ix: usize) -> Option<String> {
        let tab = self.tabs.get(ix)?;
        if !tab.config.overlay.enabled {
            return None;
        }
        let slug = tab.config.overlay.slug.trim();
        if slug.is_empty() {
            return None;
        }
        let host = if self.settings.overlay_server.lan {
            match self.overlay_server.status() {
                overlay::ServerStatus::Running {
                    lan_ip: Some(ip), ..
                } => ip.to_string(),
                _ => overlay::detect_lan_ip()
                    .map(|ip| ip.to_string())
                    .unwrap_or_else(|| "127.0.0.1".to_string()),
            }
        } else {
            "127.0.0.1".to_string()
        };
        let port = self.settings.overlay_server.port.max(1024);
        Some(format!("http://{host}:{port}/o/{slug}"))
    }

    pub(crate) fn set_tab_overlay(
        &mut self,
        ix: usize,
        cfg: tabs::OverlayConfig,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.get(ix).is_none() {
            return;
        }
        self.tabs[ix].config.overlay = cfg.sanitized();
        if self.tabs[ix].config.overlay.enabled {
            self.ensure_tab_overlay_slug(ix);
        }
        self.sync_tab_overlay_sink(ix, cx);
        self.sync_overlay_server(cx);
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn regenerate_tab_overlay_slug(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs.get(ix).is_none() {
            return;
        }
        self.tabs[ix].config.overlay.slug.clear();
        self.ensure_tab_overlay_slug(ix);
        if self.tabs[ix].config.overlay.enabled {
            self.sync_tab_overlay_sink(ix, cx);
        }
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn copy_overlay_url(&self, ix: usize, cx: &mut Context<Self>) {
        if let Some(url) = self.overlay_url_for_tab(ix) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url));
        }
    }

    pub(crate) fn open_overlay_preview(&self, ix: usize, cx: &mut Context<Self>) {
        if let Some(url) = self.overlay_url_for_tab(ix) {
            cx.open_url(&url);
        }
    }

    pub(crate) fn set_overlay_server(
        &mut self,
        mut cfg: settings::OverlayServerSettings,
        cx: &mut Context<Self>,
    ) {
        if cfg.port < 1024 {
            cfg.port = settings::DEFAULT_OVERLAY_PORT;
        }
        self.settings.overlay_server = cfg;
        self.sync_overlay_server(cx);
        self.save_settings(cx);
        cx.notify();
    }
}
