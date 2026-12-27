//! Comparing presented ticket ids with the stored ones (row 782). Ticket ids
//! are credentials: the media tickets and OBS children (bearer tickets for
//! the programme's media), the IGT review tickets and the board-recovery
//! confirmation tickets and the station-mode review tickets. A plain `==`
//! stops at the first differing byte, so its time tells how much of a guess
//! was right; these compares do not (`subtle::ConstantTimeEq`).

/// Whether `presented` is the ticket id `stored`. Every byte is compared
/// whatever the content; only the length, fixed by each id format, is not
/// secret.
pub(crate) fn ticket_id_matches(stored: &str, presented: &str) -> bool {
    use subtle::ConstantTimeEq;
    let (stored, presented) = (stored.as_bytes(), presented.as_bytes());
    stored.len() == presented.len() && bool::from(stored.ct_eq(presented))
}

#[cfg(test)]
mod tests {
    use super::ticket_id_matches;

    #[test]
    fn ticket_ids_match_only_whole() {
        let id = "obsc1.AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdEf";
        assert!(ticket_id_matches(id, id));
        assert!(ticket_id_matches("", ""));
        let mut last = id.to_string();
        last.pop();
        last.push('g');
        for presented in [
            last.as_str(),
            &id[..id.len() - 1],
            &format!("{id}x"),
            "",
            "xbsc1.AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdEf",
        ] {
            assert!(!ticket_id_matches(id, presented), "{presented}");
        }
    }

    /// Every lookup of a presented ticket id goes through
    /// `ticket_id_matches`, and none compares the ids with `==` or `!=`.
    #[test]
    fn every_ticket_id_lookup_compares_in_constant_time() {
        let sites: [(&str, &str, &[&str], &[&str]); 5] = [
            (
                "media/audience_access.rs",
                include_str!("media/audience_access.rs"),
                &["ticket_id_matches(&ticket.id, token)"],
                &["ticket.id == token", "token == ticket.id"],
            ),
            (
                "media/contract.rs",
                include_str!("media/contract.rs"),
                &["ticket_id_matches(&t.id, id)"],
                &["t.id == id", "&t.id == id", "id == &t.id"],
            ),
            (
                "igt.rs",
                include_str!("igt.rs"),
                &["ticket_id_matches(&t.id, &request.ticket)"],
                &["t.id == request.ticket", "request.ticket == t.id"],
            ),
            (
                "board_recovery/coordinator/confirm.rs",
                include_str!("board_recovery/coordinator/confirm.rs"),
                &["ticket_id_matches(&ticket.id, &request.ticket)"],
                &["ticket.id != request.ticket", "ticket.id == request.ticket"],
            ),
            (
                "station_mode_switch/runtime.rs",
                include_str!("station_mode_switch/runtime.rs"),
                &["ticket_id_matches(&t.ticket, &request.ticket)"],
                &["t.ticket == request.ticket", "request.ticket == t.ticket"],
            ),
        ];
        for (path, source, required, forbidden) in sites {
            for needle in required {
                assert!(source.contains(needle), "{path}: {needle} missing");
            }
            for needle in forbidden {
                assert!(!source.contains(needle), "{path}: {needle}");
            }
        }
        // Session media tickets: both the lookup and the renewal.
        let contract = include_str!("media/contract.rs");
        assert_eq!(contract.matches("ticket_id_matches(&t.id, id)").count(), 2);
    }
}
