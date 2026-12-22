//! User-defined suppress list: messages matching any entry stay in the feed but
//! are rendered at very low contrast (dimmed but readable), so the eye skips
//! them while they remain available. The middle tier between "show" and
//! [`IgnoreList`](crate::IgnoreList) (which hides entirely).
//!
//! Same entry grammar as the ignore list (see `term_rules`): a plain phrase,
//! `re:<regex>`, or `user:[platform/]<name>` to dim everything a user sends.
//! Unlike ignore, suppression is **always** a per-view render
//! concern — a suppressed message must still render, so it is never dropped at
//! ingest.

crate::term_rules::define_term_rule_list! {
    /// A compiled set of suppress rules. Cheap to clone (regexes are `Arc`-backed
    /// internally); rebuild it when the settings list changes.
    pub struct SuppressList;
    new_doc = "Builds the list from raw settings entries. Blank entries, invalid \
        regexes, and malformed user rules are skipped.";
    match_doc = "Whether the message matches any suppress rule — its text against the \
        phrase/regex rules, or its author against the `user:` rules — so it \
        should be dimmed.";
}

#[cfg(test)]
mod tests {
    use super::SuppressList;
    use crate::message::Platform;
    use crate::term_rules::test_message as msg;

    #[test]
    fn matches_message_on_text_or_author() {
        let l = SuppressList::new(["buy now".to_string(), "user:streamelements".to_string()]);
        assert!(l.matches_message(&msg(Platform::Twitch, "someone", "hey BUY NOW cheap")));
        assert!(l.matches_message(&msg(Platform::Twitch, "StreamElements", "hello")));
        assert!(l.matches_message(&msg(Platform::Kick, "StreamElements", "hello")));
        assert!(!l.matches_message(&msg(Platform::Kick, "someone", "hello")));
    }
}
