//! App-side glue for link previews: the process-wide [`PreviewCache`] (with the
//! registered providers) plus the driver that runs a fetch on the tokio runtime
//! and delivers the result to the gpui side over a smol channel.
//!
//! The cache/data live in `bks-preview`; the providers live in their platform
//! crates. This module wires them together and owns the one shared instance,
//! mirroring `image_cache::LruImageCache::shared`.

use std::sync::Arc;
use std::sync::OnceLock;

use bks_kick::KickClipPreviewProvider;
use bks_preview::{LinkPreview, Lookup, PreviewCache};
use bks_twitch::TwitchClipPreviewProvider;
use bks_youtube::YoutubePreviewProvider;
use tokio::runtime::Handle;

/// The one app-wide preview cache. Providers are registered on first use.
/// **Adding a provider (e.g. Twitch clips) = one more entry here.**
static CACHE: OnceLock<Arc<PreviewCache>> = OnceLock::new();
static FETCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

/// The shared preview cache, initializing it (and its providers) on first call.
pub fn cache() -> &'static Arc<PreviewCache> {
    CACHE.get_or_init(|| {
        Arc::new(PreviewCache::new(vec![
            Box::new(YoutubePreviewProvider::new()),
            Box::new(TwitchClipPreviewProvider::new()),
            Box::new(KickClipPreviewProvider::new()),
        ]))
    })
}

/// Whether any provider can preview `url` (cheap; no fetch). Used by the hover
/// wiring to decide whether to even arm a preview.
pub fn is_supported(url: &str) -> bool {
    cache().is_supported(url)
}

/// The first `Link` element in `msg` whose URL a provider can preview, if any —
/// the link the inline card shows (one card per message). Cheap: URL matching
/// only, no fetch.
pub fn first_previewable_url(msg: &bks_core::Message) -> Option<String> {
    msg.elements.iter().find_map(|el| match el {
        bks_core::MessageElement::Link(link) if is_supported(&link.url) => Some(link.url.clone()),
        _ => None,
    })
}

/// The outcome of asking for a URL's preview, for the view to render.
pub enum PreviewState {
    /// Ready to show.
    Ready(Arc<LinkPreview>),
    /// A fetch is in flight; show nothing yet (a repaint comes when it lands).
    Loading,
    /// Not previewable, or recently failed — show nothing.
    None,
}

/// Reads `url`'s current preview state **without** starting a fetch — for the
/// render path, which must not spawn work (the hover [`lookup`] already armed any
/// needed fetch). A *failed* fetch reads as `None` (hide the card), not `Loading`.
pub fn peek(url: &str) -> PreviewState {
    match cache().lookup_peek(url) {
        Lookup::Ready(preview) => PreviewState::Ready(preview),
        Lookup::Pending => PreviewState::Loading,
        Lookup::Unsupported | Lookup::Failed => PreviewState::None,
    }
}

/// Looks up `url`'s preview. If a fetch needs starting, spawns it on `rt` and
/// delivers the URL over `notify` when it completes (so the view can repaint and
/// re-query the now-`Ready` cache). Returns the current state to render.
pub fn lookup(url: &str, rt: &Handle, notify: smol::channel::Sender<String>) -> PreviewState {
    let result = cache().lookup(url);
    if let Some(request) = result.to_fetch {
        let url = url.to_string();
        rt.spawn(async move {
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                let _permit = FETCHES.acquire().await?;
                cache().fetch(&request).await
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("preview fetch timed out")));
            cache().store(request, outcome);
            // Wake the view; it re-queries the cache (now Ready/Failed).
            let _ = notify.send(url).await;
        });
    }
    match result.state {
        Lookup::Ready(preview) => PreviewState::Ready(preview),
        Lookup::Pending => PreviewState::Loading,
        Lookup::Unsupported | Lookup::Failed => PreviewState::None,
    }
}
