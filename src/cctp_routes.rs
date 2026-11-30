//! Routes of `cctp_burn` deposits and the refusal of a configuration change
//! that would strand them (amendment 0008 A1a, `REQ-SW-19`). The route of a
//! deposit is fixed in the store when its first sweep is planned; a hold
//! release goes to that route, or to the one its registration computes while
//! none is stored. The sweeper and the chain wiring are T-005-04's: nothing
//! here reads a chain.

use crate::config::{CctpBurnTarget, ChainConfig, SweepTarget, TargetKind};
use crate::db::{Db, DepositRoute, Route, RouteChange};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The route a registration's deposits of this token would take now:
/// `None` when the token's target is not `cctp_burn` (no route is stored), else
/// `cctp_burn` for a listed client (with the target's keys as they are now) and
/// `others` for everyone else.
pub fn wanted_route(token_target: &SweepTarget, registration_url: &str) -> Option<DepositRoute> {
    let cctp = token_target.cctp.as_ref()?;
    Some(if token_target.serves_client(registration_url) {
        DepositRoute::cctp_burn(target_snapshot(cctp).to_string())
    } else {
        DepositRoute::others()
    })
}

/// What detection logs about a deposit of a `cctp_burn` token (`REQ-SW-19`): the
/// route its registration takes and why, so a registration that misses the
/// client list (by a typo, say) shows in the log instead of being held silently.
/// `None` when the token's target is not `cctp_burn`. The registration's URL is
/// logged as its client form (origin and path), never with a query.
pub fn route_log_line(token_target: &SweepTarget, registration_url: &str) -> Option<String> {
    let cctp = token_target.cctp.as_ref()?;
    let client = crate::config::ClientUrl::of_registration(registration_url)
        .map(|c| c.to_string())
        .unwrap_or_else(|| "(not a client URL)".to_string());
    Some(if token_target.serves_client(registration_url) {
        format!(
            "route cctp_burn to {} (registration {client} is a listed client)",
            cctp.destination
        )
    } else {
        let others = match cctp.others.kind {
            TargetKind::Hold => "hold".to_string(),
            _ => format!(
                "transfer to {}",
                cctp.others.address.as_deref().unwrap_or("-")
            ),
        };
        format!(
            "route others ({others}): registration {client} is not among the cctp_burn target's \
             {} client(s)",
            cctp.clients.len()
        )
    })
}

/// The target a stored route sends a deposit to, under the current
/// configuration of its token. `cctp_burn` is the token's target; `others` is
/// that target's `others`. A token that no longer has a `cctp_burn` target
/// (only possible while the deposit is not committed to it) goes to whatever its
/// target is.
pub fn target_for_route(token_target: &SweepTarget, route: Route) -> &SweepTarget {
    match (&token_target.cctp, route) {
        (Some(cctp), Route::Others) => &cctp.others,
        _ => token_target,
    }
}

/// Where a held deposit goes when its token's hold is released (`REQ-SW-6`,
/// `REQ-SW-19`): the route stored for it, or, while none is stored, the one its
/// registration computes now. A stored `cctp_burn` route with no committing part
/// (`committed` false: nothing burning, burned, attested or minted) yields to the
/// registration's current route, as `plan_deposit_route` does (amendment A1a).
/// Returns the route that applies (`None` when the token's target is not
/// `cctp_burn`) and the target.
pub fn release_target<'a>(
    token_target: &'a SweepTarget,
    registration_url: &str,
    stored: Option<&DepositRoute>,
    committed: bool,
) -> (Option<Route>, &'a SweepTarget) {
    let stored = stored.filter(|s| s.route != Route::CctpBurn || committed);
    let route = match stored {
        Some(stored) => Some(stored.route),
        None => wanted_route(token_target, registration_url).map(|r| r.route),
    };
    match route {
        Some(route) => (Some(route), target_for_route(token_target, route)),
        None => (None, token_target),
    }
}

/// `release_target` for a stored deposit: reads its route and whether it is
/// committed from the store.
pub fn release_deposit_target<'a>(
    db: &Db,
    chain: &str,
    deposit_key: &str,
    token_target: &'a SweepTarget,
    registration_url: &str,
) -> Result<(Option<Route>, &'a SweepTarget)> {
    let stored = db.get_deposit_route(chain, deposit_key)?;
    let committed = db.cctp_deposit_committed(chain, deposit_key)?;
    Ok(release_target(
        token_target,
        registration_url,
        stored.as_ref(),
        committed,
    ))
}

/// A deposit's route when its first sweep is planned (or planned again): stored
/// if none is, and then the one that stands. The store keeps a route fixed once
/// a part of the deposit was burned, and lets a `cctp_burn` route with no part
/// ever burned take the registration's current one, which is logged. Returns the
/// route that stands (`None` when the token's target is not `cctp_burn`) and its
/// target.
pub fn plan_deposit_route<'a>(
    db: &Db,
    chain: &str,
    deposit_key: &str,
    token_address: &str,
    token_target: &'a SweepTarget,
    registration_url: &str,
) -> Result<(Option<Route>, &'a SweepTarget)> {
    let Some(wanted) = wanted_route(token_target, registration_url) else {
        return Ok((None, token_target));
    };
    let fix = db.fix_deposit_route(chain, deposit_key, token_address, &wanted)?;
    if let RouteChange::Replaced { from } = &fix.change {
        tracing::info!(
            "[{chain}] deposit {deposit_key}: route {} -> {} (no part was ever burned; its \
             registration's current route applies, REQ-SW-19)",
            from.route.as_str(),
            fix.effective.route.as_str()
        );
    }
    let route = fix.effective.route;
    Ok((Some(route), target_for_route(token_target, route)))
}

/// The keys of a `cctp_burn` target that a deposit's route depends on, as
/// canonical JSON (`REQ-SW-19`): every key of amendment 0008 A1, `clients`
/// sorted, and `others` in full. Stored with each `cctp_burn` route.
pub fn target_snapshot(cctp: &CctpBurnTarget) -> Value {
    let mut clients: Vec<String> = cctp.clients.iter().map(ToString::to_string).collect();
    clients.sort();
    json!({
        "token_messenger": cctp.token_messenger.to_string(),
        "message_transmitter": cctp.message_transmitter.to_string(),
        "destination": cctp.destination,
        "destination_token": cctp.destination_token.to_string(),
        "source_domain": cctp.source_domain,
        "destination_domain": cctp.destination_domain,
        "mint_recipient": cctp.mint_recipient.to_string(),
        "attestation_url": cctp.attestation_url,
        "min_finality_threshold": cctp.min_finality_threshold,
        "max_fee": cctp.max_fee.to_string(),
        "clients": clients,
        "others": describe_target(&cctp.others),
    })
}

fn describe_target(t: &SweepTarget) -> Value {
    json!({
        "kind": match t.kind {
            TargetKind::Transfer => "transfer",
            TargetKind::Hold => "hold",
            TargetKind::CctpBurn => "cctp_burn",
        },
        "address": t.address,
        "min": t.min.map(|v| v.to_string()),
        "max": t.max.map(|v| v.to_string()),
        "admits_only": t.admits_only,
        "per_sender": t.per_sender,
        "per_transfer": t.per_transfer,
        "notify_url": t.notify_url,
        "notify_token_env": t.notify_token_env,
    })
}

/// The keys that differ between a stored snapshot and the target now.
fn changed_keys(stored: &str, current: &CctpBurnTarget) -> Vec<String> {
    let now = target_snapshot(current);
    let (Ok(Value::Object(then)), Value::Object(now)) =
        (serde_json::from_str::<Value>(stored), now)
    else {
        return vec!["(unreadable stored snapshot)".to_string()];
    };
    // Only the keys the stored snapshot has: a later release may add (or drop) a
    // key, and that must not refuse boot for deposits planned before it.
    let mut keys: Vec<String> = then
        .iter()
        .filter(|(k, v)| now.get(*k).is_some_and(|n| n != *v))
        .map(|(k, _)| k.clone())
        .collect();
    keys.sort();
    keys
}

/// The startup check of `REQ-SW-19`: configuration that drops a `cctp_burn`
/// target, or changes any of its keys (amendment 0008 A1, `clients` and `others`
/// included), is refused while any deposit routed to it is committed: a part
/// burning, burned or attested, or part-swept with parts still owed. A deposit
/// with a stored `cctp_burn` route and no part ever burned is not committed, and
/// takes its registration's current route when next planned.
pub fn refuse_config_change(db: &Db, chains: &[ChainConfig]) -> Result<()> {
    let committed = db.committed_cctp_deposits(None, None)?;
    if committed.is_empty() {
        return Ok(());
    }
    // (chain, token) -> (deposits, what is wrong)
    let mut problems: BTreeMap<(String, String), (Vec<String>, Vec<String>)> = BTreeMap::new();
    for deposit in committed {
        let current = chains
            .iter()
            .find(|c| c.name == deposit.chain)
            .map(|c| c.target_for_token(&deposit.token_address))
            .and_then(|t| t.cctp);
        let wrong: Vec<String> = match &current {
            None => vec!["the target is dropped".to_string()],
            Some(cctp) => {
                let keys = changed_keys(&deposit.target_snapshot, cctp);
                if keys.is_empty() {
                    continue;
                }
                vec![format!("changed: {}", keys.join(", "))]
            }
        };
        let entry = problems
            .entry((deposit.chain, deposit.token_address))
            .or_default();
        entry.0.push(deposit.deposit_key);
        for w in wrong {
            if !entry.1.contains(&w) {
                entry.1.push(w);
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = problems
        .into_iter()
        .map(|((chain, token), (deposits, wrong))| {
            format!(
                "{chain} {token}: {} ({} committed deposit(s), e.g. {})",
                wrong.join("; "),
                deposits.len(),
                deposits[0]
            )
        })
        .collect();
    bail!(
        "refusing to start: the configuration drops or edits a cctp_burn target that deposits \
         routed to it still depend on (a part in flight, burned, or part-swept with parts \
         still owed; REQ-SW-19). Restore the target, or wait until those deposits are settled. {}",
        lines.join(" | ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_chains_toml;

    const BASE_USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    const CLIENT: &str = "https://client.example.invalid/hooks/reserve";
    const STRANGER: &str = "https://client.example.invalid/hooks/third";

    fn load(replace: &[(&str, &str)]) -> ChainConfig {
        let mut toml = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/cctp_burn/valid.toml"),
        )
        .unwrap();
        for (from, to) in replace {
            assert!(toml.contains(from), "fixture lacks {from}");
            toml = toml.replace(from, to);
        }
        parse_chains_toml(&toml).unwrap().remove(0)
    }

    #[test]
    fn req_sw_19_the_wanted_route_follows_the_registration() {
        let chain = load(&[]);
        let target = chain.target_for_token(BASE_USDC);
        let served = wanted_route(&target, CLIENT).unwrap();
        assert_eq!(served.route, Route::CctpBurn);
        assert!(served.target_snapshot.is_some());
        assert_eq!(
            wanted_route(&target, STRANGER),
            Some(DepositRoute::others())
        );
        // A token whose target is not cctp_burn has no route to store.
        let plain = chain.target_for_token("0xdac17f958d2ee523a2206206994597c13d831ec7");
        assert_eq!(wanted_route(&plain, CLIENT), None);
    }

    #[test]
    fn req_sw_19_a_hold_release_goes_to_the_stored_route_else_the_computed_one() {
        let chain = load(&[]);
        let target = chain.target_for_token(BASE_USDC);

        // Nothing stored: each held deposit goes to its registration's route.
        let (route, to) = release_target(&target, CLIENT, None, false);
        assert_eq!(
            (route, to.kind),
            (Some(Route::CctpBurn), TargetKind::CctpBurn)
        );
        let (route, to) = release_target(&target, STRANGER, None, false);
        assert_eq!((route, to.kind), (Some(Route::Others), TargetKind::Hold));

        // A stored route wins over the registration, in either direction.
        let (route, to) = release_target(&target, CLIENT, Some(&DepositRoute::others()), false);
        assert_eq!((route, to.kind), (Some(Route::Others), TargetKind::Hold));
        let stored = DepositRoute::cctp_burn("{}");
        let (route, to) = release_target(&target, STRANGER, Some(&stored), true);
        assert_eq!(
            (route, to.kind),
            (Some(Route::CctpBurn), TargetKind::CctpBurn)
        );
        // With no committing part it yields to the registration's current route
        // (amendment A1a).
        let (route, to) = release_target(&target, STRANGER, Some(&stored), false);
        assert_eq!((route, to.kind), (Some(Route::Others), TargetKind::Hold));
        let (route, to) = release_target(&target, CLIENT, Some(&stored), false);
        assert_eq!(
            (route, to.kind),
            (Some(Route::CctpBurn), TargetKind::CctpBurn)
        );

        // A token with no cctp_burn target is released to its own target.
        let plain = chain.target_for_token("0xdac17f958d2ee523a2206206994597c13d831ec7");
        let (route, to) = release_target(&plain, CLIENT, None, false);
        assert_eq!((route, to), (None, &plain));
    }

    #[test]
    fn req_sw_19_a_stored_others_route_follows_the_others_target() {
        // others as a transfer table: the deposit goes there, not to the reserve.
        let toml = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/cctp_burn/valid_two_clients_others_table.toml"),
        )
        .unwrap();
        let chain = parse_chains_toml(&toml).unwrap().remove(0);
        let target = chain.target_for_token(BASE_USDC);
        let (route, to) = release_target(&target, "https://nobody.example.invalid/x", None, false);
        assert_eq!(
            (route, to.kind),
            (Some(Route::Others), TargetKind::Transfer)
        );
        assert_eq!(
            to.address.as_deref(),
            Some("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
    }

    #[test]
    fn req_sw_19_the_snapshot_names_every_key_and_ignores_client_order() {
        let a = load(&[]);
        let b = load(&[(
            "clients = [\"https://client.example.invalid/hooks/reserve\"]",
            "clients = [\"https://client.example.invalid/hooks/reserve\", \
             \"https://client.example.invalid/hooks/other\"]",
        )]);
        let c = load(&[(
            "clients = [\"https://client.example.invalid/hooks/reserve\"]",
            "clients = [\"https://client.example.invalid/hooks/other\", \
             \"https://client.example.invalid/hooks/reserve\"]",
        )]);
        let snap = |c: &ChainConfig| target_snapshot(&c.target_for_token(BASE_USDC).cctp.unwrap());
        assert_ne!(snap(&a), snap(&b));
        assert_eq!(snap(&b), snap(&c));
        let stored = snap(&a).to_string();
        let now = b.target_for_token(BASE_USDC).cctp.unwrap();
        assert_eq!(changed_keys(&stored, &now), ["clients"]);
        assert!(changed_keys(&stored, &a.target_for_token(BASE_USDC).cctp.unwrap()).is_empty());
    }

    #[test]
    fn req_sw_19_a_snapshot_without_a_newer_key_is_not_a_change() {
        let chain = load(&[]);
        let now = chain.target_for_token(BASE_USDC).cctp.unwrap();
        let mut stored = target_snapshot(&now);
        stored.as_object_mut().unwrap().remove("max_fee");
        stored.as_object_mut().unwrap().remove("others");
        assert!(changed_keys(&stored.to_string(), &now).is_empty());
        // A key the stored snapshot has is still compared; a key now gone is not.
        stored["attestation_url"] = json!("https://elsewhere.example.invalid");
        stored["retired_key"] = json!(1);
        assert_eq!(changed_keys(&stored.to_string(), &now), ["attestation_url"]);
    }

    #[test]
    fn req_sw_19_every_key_of_the_target_is_in_the_snapshot() {
        let base = load(&[]);
        let stored = target_snapshot(&base.target_for_token(BASE_USDC).cctp.unwrap()).to_string();
        for (from, to, key) in [
            ("attestation_url = \"https://attestation.example.invalid\"",
             "attestation_url = \"https://attestation2.example.invalid\"", "attestation_url"),
            ("source_domain = 6", "source_domain = 5", "source_domain"),
            ("destination_domain = 7", "destination_domain = 8", "destination_domain"),
            ("mint_recipient = \"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
             "mint_recipient = \"0xdddddddddddddddddddddddddddddddddddddddd\"", "mint_recipient"),
            ("others = \"hold\"", "others = { kind = \"transfer\", address = \"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" }", "others"),
        ] {
            let changed = load(&[(from, to)]);
            let now = changed.target_for_token(BASE_USDC).cctp.unwrap();
            assert_eq!(changed_keys(&stored, &now), [key], "{key}");
        }
    }
}
