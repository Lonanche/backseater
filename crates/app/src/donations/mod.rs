//! Third-party donation feeds (Streamlabs & StreamElements) attached to a
//! specific channel tab.
//!
//! Each configured channel tab owns a [`DonationHandle`] inside its
//! [`ChannelModel`](crate::channel_store::ChannelModel). Editing or removing a
//! Streamlabs/StreamElements token hot-reloads only the affected provider's
//! WebSocket worker without disturbing Twitch/Kick/YouTube/TikTok chat.

pub mod store;
mod streamelements;
mod streamlabs;

use std::collections::{HashSet, VecDeque};

use bks_core::Platform;
use bks_platform::{ChatEvent, DonationProvider, EventDetails, EventKind, EventPayload};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::source_hub::EventSink;

/// The pair of optional third-party donation tokens configured for one channel tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DonationTokens {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streamlabs_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streamelements_token: Option<String>,
}

impl DonationTokens {
    pub fn normalize(&mut self) {
        self.streamlabs_token = self
            .streamlabs_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.streamelements_token = self
            .streamelements_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    pub fn is_empty(&self) -> bool {
        self.streamlabs_token.is_none() && self.streamelements_token.is_none()
    }

    pub fn token(&self, provider: DonationProvider) -> Option<&str> {
        match provider {
            DonationProvider::Streamlabs => self.streamlabs_token.as_deref(),
            DonationProvider::StreamElements => self.streamelements_token.as_deref(),
        }
    }

    pub fn set_token(&mut self, provider: DonationProvider, value: Option<String>) {
        let cleaned = value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match provider {
            DonationProvider::Streamlabs => self.streamlabs_token = cleaned,
            DonationProvider::StreamElements => self.streamelements_token = cleaned,
        }
    }
}

/// Live connection state of one donation provider worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ProviderConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected {
        /// Optional resolved channel name (StreamElements `/channels/me`).
        detail: Option<String>,
    },
    Error(String),
}

impl ProviderConnectionState {
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }

    pub fn short_label(&self) -> String {
        match self {
            Self::Disconnected => "Not connected".into(),
            Self::Connecting => "Connecting…".into(),
            Self::Connected { detail: Some(name) } => format!("Connected · {name}"),
            Self::Connected { detail: None } => "Connected".into(),
            Self::Error(_) => "Connection error".into(),
        }
    }

    pub fn error_detail(&self) -> Option<&str> {
        match self {
            Self::Error(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

/// Snapshot of live connection state for both donation providers on a channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DonationStatus {
    pub streamlabs: ProviderConnectionState,
    pub streamelements: ProviderConnectionState,
}

impl DonationStatus {
    pub fn get(&self, provider: DonationProvider) -> &ProviderConnectionState {
        match provider {
            DonationProvider::Streamlabs => &self.streamlabs,
            DonationProvider::StreamElements => &self.streamelements,
        }
    }

    pub fn set(&mut self, provider: DonationProvider, state: ProviderConnectionState) {
        match provider {
            DonationProvider::Streamlabs => self.streamlabs = state,
            DonationProvider::StreamElements => self.streamelements = state,
        }
    }

    pub fn any_active(&self) -> bool {
        !matches!(self.streamlabs, ProviderConnectionState::Disconnected)
            || !matches!(self.streamelements, ProviderConnectionState::Disconnected)
    }
}

/// Normalized donation event produced by either provider before conversion into
/// a [`ChatEvent::Event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DonationEvent {
    pub provider: DonationProvider,
    pub id: String,
    pub donor: String,
    pub amount_formatted: String,
    pub message: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub is_test: bool,
}

pub(crate) fn update_provider_status(
    tx: &watch::Sender<DonationStatus>,
    provider: DonationProvider,
    state: ProviderConnectionState,
) {
    tx.send_modify(|status| {
        if status.get(provider) != &state {
            status.set(provider, state);
        }
    });
}

/// Converts a normalized [`DonationEvent`] into a [`ChatEvent::Event`] ready for
/// the channel model (retains into Events panel + optional chat log row).
pub(crate) fn donation_to_chat_event(platform: Platform, ev: DonationEvent) -> ChatEvent {
    let provider_label = ev.provider.label();
    let test_prefix = if ev.is_test { "[Test] " } else { "" };
    let text = match &ev.message {
        Some(msg) => format!(
            "{test_prefix}{} donated {} via {provider_label}: {msg}",
            ev.donor, ev.amount_formatted
        ),
        None => format!(
            "{test_prefix}{} donated {} via {provider_label}",
            ev.donor, ev.amount_formatted
        ),
    };
    ChatEvent::Event(Box::new(EventPayload {
        platform,
        kind: EventKind::Donation,
        text,
        timestamp: ev.timestamp,
        message: None,
        details: EventDetails {
            actor: Some(ev.donor),
            compact: Some(format!("donated {}", ev.amount_formatted)),
            accent: Some(ev.provider.accent_color()),
            donation_provider: Some(ev.provider),
            donation_amount: Some(ev.amount_formatted),
            donation_message: ev.message,
            is_test: ev.is_test,
            ..Default::default()
        },
    }))
}

/// Bounded set of recently-seen external donation IDs so reconnect replays never
/// double-post into the events panel.
#[derive(Default)]
pub(crate) struct SeenIds {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenIds {
    const CAP: usize = 256;

    pub(crate) fn insert(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        if !self.set.insert(id.to_string()) {
            return false;
        }
        self.order.push_back(id.to_string());
        while self.order.len() > Self::CAP {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

/// Extracts a floating-point amount from either a JSON number or numeric string.
pub(crate) fn parse_amount(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.as_u64().map(|n| n as f64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite() && *n >= 0.0)
}

/// Formats a numeric tip amount with its ISO currency code (e.g. `10.0, "USD"` → `"$10.00"`).
pub fn format_currency(amount: f64, currency: &str) -> String {
    let code = currency.trim().to_ascii_uppercase();
    let zero_decimal = matches!(code.as_str(), "JPY" | "KRW" | "VND" | "CLP");
    let number = if zero_decimal {
        format!("{:.0}", amount.round())
    } else {
        format!("{amount:.2}")
    };
    match code.as_str() {
        "USD" => format!("${number}"),
        "EUR" => format!("€{number}"),
        "GBP" => format!("£{number}"),
        "JPY" => format!("¥{number}"),
        "KRW" => format!("₩{number}"),
        "CAD" => format!("CA${number}"),
        "AUD" => format!("A${number}"),
        "NZD" => format!("NZ${number}"),
        "BRL" => format!("R${number}"),
        "RUB" => format!("₽{number}"),
        "TRY" => format!("₺{number}"),
        "PLN" => format!("{number} zł"),
        "" => format!("${number}"),
        other => format!("{number} {other}"),
    }
}

/// Minimal RFC 3986 percent-encoder for query parameters (tokens/reconnect tokens).
pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Manages the live Streamlabs and StreamElements background workers for one
/// channel model. Dropping the handle aborts both workers cleanly.
pub struct DonationHandle {
    rt: Handle,
    platform: Platform,
    sink: EventSink,
    tokens: DonationTokens,
    status_tx: watch::Sender<DonationStatus>,
    sl_task: Option<tokio::task::JoinHandle<()>>,
    se_task: Option<tokio::task::JoinHandle<()>>,
}

impl DonationHandle {
    /// Starts workers for any tokens already saved in `initial_tokens`.
    pub(crate) fn start(
        rt: Handle,
        platform: Platform,
        sink: EventSink,
        initial_tokens: DonationTokens,
    ) -> Self {
        let (status_tx, _) = watch::channel(DonationStatus::default());
        let mut handle = Self {
            rt,
            platform,
            sink,
            tokens: DonationTokens::default(),
            status_tx,
            sl_task: None,
            se_task: None,
        };
        handle.apply_tokens(initial_tokens);
        handle
    }

    /// Creates an inert handle (for unit tests that don't spin up real sockets).
    #[cfg(test)]
    pub(crate) fn inert(rt: Handle, platform: Platform, sink: EventSink) -> Self {
        let (status_tx, _) = watch::channel(DonationStatus::default());
        Self {
            rt,
            platform,
            sink,
            tokens: DonationTokens::default(),
            status_tx,
            sl_task: None,
            se_task: None,
        }
    }

    pub fn subscribe_status(&self) -> watch::Receiver<DonationStatus> {
        self.status_tx.subscribe()
    }

    pub fn status(&self) -> DonationStatus {
        self.status_tx.borrow().clone()
    }

    /// Hot-reloads only the provider(s) whose token actually changed.
    pub fn apply_tokens(&mut self, mut next: DonationTokens) {
        next.normalize();
        if next.streamlabs_token != self.tokens.streamlabs_token {
            if let Some(task) = self.sl_task.take() {
                task.abort();
            }
            match &next.streamlabs_token {
                Some(token) => {
                    let token = token.clone();
                    let platform = self.platform;
                    let sink = self.sink.clone();
                    let status_tx = self.status_tx.clone();
                    self.sl_task = Some(self.rt.spawn(async move {
                        streamlabs::run(token, platform, sink, status_tx).await;
                    }));
                }
                None => {
                    update_provider_status(
                        &self.status_tx,
                        DonationProvider::Streamlabs,
                        ProviderConnectionState::Disconnected,
                    );
                }
            }
        }
        if next.streamelements_token != self.tokens.streamelements_token {
            if let Some(task) = self.se_task.take() {
                task.abort();
            }
            match &next.streamelements_token {
                Some(token) => {
                    let token = token.clone();
                    let platform = self.platform;
                    let sink = self.sink.clone();
                    let status_tx = self.status_tx.clone();
                    self.se_task = Some(self.rt.spawn(async move {
                        streamelements::run(token, platform, sink, status_tx).await;
                    }));
                }
                None => {
                    update_provider_status(
                        &self.status_tx,
                        DonationProvider::StreamElements,
                        ProviderConnectionState::Disconnected,
                    );
                }
            }
        }
        self.tokens = next;
    }

    /// Emits a local preview donation event into the channel's feed so the
    /// streamer can verify how donations appear and sound in the Events panel.
    pub fn send_test_donation(&self, provider: DonationProvider) {
        let ev = DonationEvent {
            provider,
            id: format!("local-test-{}", Utc::now().timestamp_millis()),
            donor: "TestDonor".into(),
            amount_formatted: "$5.00".into(),
            message: Some(format!("Test donation preview from {}!", provider.label())),
            timestamp: Utc::now(),
            is_test: true,
        };
        let chat_ev = donation_to_chat_event(self.platform, ev);
        let sink = self.sink.clone();
        self.rt.spawn(async move {
            let _ = sink.send(chat_ev).await;
        });
    }
}

impl Drop for DonationHandle {
    fn drop(&mut self) {
        if let Some(task) = self.sl_task.take() {
            task.abort();
        }
        if let Some(task) = self.se_task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_common_and_fallback_currencies() {
        assert_eq!(format_currency(10.0, "USD"), "$10.00");
        assert_eq!(format_currency(4.5, "eur"), "€4.50");
        assert_eq!(format_currency(500.0, "JPY"), "¥500");
        assert_eq!(format_currency(25.0, "PLN"), "25.00 zł");
        assert_eq!(format_currency(12.34, "CHF"), "12.34 CHF");
    }

    #[test]
    fn percent_encodes_token_special_chars() {
        assert_eq!(percent_encode("abc+123/==&?"), "abc%2B123%2F%3D%3D%26%3F");
        assert_eq!(percent_encode("eyJ_123-abc.def~"), "eyJ_123-abc.def~");
    }

    #[test]
    fn seen_ids_dedupes_and_evicts_oldest() {
        let mut seen = SeenIds::default();
        assert!(seen.insert("a"));
        assert!(!seen.insert("a"));
        for i in 0..SeenIds::CAP + 5 {
            assert!(seen.insert(&format!("id-{i}")));
        }
        // "a" was evicted past capacity.
        assert!(seen.insert("a"));
    }

    #[test]
    fn converts_donation_into_structured_chat_event() {
        let ev = DonationEvent {
            provider: DonationProvider::StreamElements,
            id: "tip-1".into(),
            donor: "DonorOne".into(),
            amount_formatted: "$25.00".into(),
            message: Some("GGs!".into()),
            timestamp: Utc::now(),
            is_test: false,
        };
        let ChatEvent::Event(payload) = donation_to_chat_event(Platform::Kick, ev) else {
            panic!("expected ChatEvent::Event");
        };
        assert_eq!(payload.platform, Platform::Kick);
        assert_eq!(payload.kind, EventKind::Donation);
        assert_eq!(payload.details.actor.as_deref(), Some("DonorOne"));
        assert_eq!(
            payload.details.donation_provider,
            Some(DonationProvider::StreamElements)
        );
        assert_eq!(payload.details.donation_amount.as_deref(), Some("$25.00"));
        assert_eq!(payload.details.donation_message.as_deref(), Some("GGs!"));
        assert!(!payload.details.is_test);
    }
}
