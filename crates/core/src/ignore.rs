//! User-defined ignore list: messages matching any entry are hidden from chat.
//! The inverse of [`MentionMatcher`](crate::MentionMatcher) — same "build from
//! settings, test per message" shape, but it filters instead of highlighting.
//!
//! The entry grammar (shared with [`SuppressList`](crate::SuppressList) — see
//! `term_rules`): a plain phrase (case-insensitive substring of the text),
//! `re:<regex>`, or `user:[platform/]<name>` to hide everything a user sends
//! (optionally on one platform only).

crate::term_rules::define_term_rule_list! {
    /// A compiled set of ignore rules. Cheap to clone (regexes are `Arc`-backed
    /// internally); rebuild it when the settings list changes.
    pub struct IgnoreList;
    new_doc = "Builds the list from raw settings entries. Blank entries, invalid \
        regexes, and malformed user rules are skipped (so a typo can't crash or \
        silently swallow everything).";
    match_doc = "Whether the message matches any ignore rule — its text against the \
        phrase/regex rules, or its author against the `user:` rules — so it \
        should be hidden.";
}

#[cfg(test)]
mod tests {
    use super::IgnoreList;
    use crate::message::Platform;
    use crate::term_rules::test_message as msg;

    #[test]
    fn matches_message_on_text_or_author() {
        let l = IgnoreList::new(["spam".to_string(), "user:kick/kickbot".to_string()]);
        assert!(l.matches_message(&msg(Platform::Twitch, "someone", "this is SPAM")));
        assert!(l.matches_message(&msg(Platform::Kick, "KickBot", "hello")));
        assert!(!l.matches_message(&msg(Platform::Twitch, "KickBot", "hello")));
        assert!(!l.matches_message(&msg(Platform::Kick, "someone", "hello")));
    }
}
