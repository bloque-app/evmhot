//! CCTP V2 burn targets (amendment 0008, F-005): the pre-burn reads and the
//! pure check over them (`REQ-SW-16`). No chain calls are made here; the
//! caller reads the contracts and hands the values over.

use alloy::primitives::{Address, U256};
use std::fmt;

use crate::config::CctpBurnTarget;

/// What one pre-burn pass read from the chains, for one amount.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreBurnReads {
    /// The source messenger's `localDomain`.
    pub source_local_domain: u32,
    /// The destination transmitter's `localDomain`.
    pub destination_local_domain: u32,
    /// The messenger's `localMinter`.
    pub local_minter: Address,
    /// The minter's burn limit per message for the token.
    pub burn_limit: U256,
    /// The destination minter's local token for (source domain, token).
    pub destination_local_token: Address,
    /// The messenger's minimum fee for the amount.
    pub min_fee: MinFee,
}

/// The messenger's minimum-fee read. A messenger without a fee switch
/// reverts that call, and a revert reads as a zero fee.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MinFee {
    Amount(U256),
    Reverted,
}

impl MinFee {
    pub fn amount(&self) -> U256 {
        match self {
            MinFee::Amount(fee) => *fee,
            MinFee::Reverted => U256::ZERO,
        }
    }
}

/// The result of attempting the reads: values, or a failure in transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    Read(PreBurnReads),
    /// A read failed in transport (not a contract revert of the fee call).
    Transport(String),
}

/// One way the chain disagrees with the configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CctpMismatch {
    SourceDomain {
        configured: u32,
        read: u32,
    },
    DestinationDomain {
        configured: u32,
        read: u32,
    },
    /// The messenger reports no local minter.
    NoLocalMinter,
    /// The target's `max` is above the minter's burn limit.
    MaxAboveBurnLimit {
        max: U256,
        limit: U256,
    },
    /// The destination minter's local token is not the configured one.
    DestinationToken {
        configured: Address,
        read: Address,
    },
    MinFeeAboveMaxFee {
        min_fee: U256,
        max_fee: U256,
    },
    /// A read the check needs answered, but not with a value: the contract
    /// reverted, or returned nothing decodable (no contract at a configured
    /// address, say). Unlike a transport failure, that is the chain's answer.
    Unreadable(String),
}

impl fmt::Display for CctpMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceDomain { configured, read } => {
                write!(
                    f,
                    "source_domain is {configured}, the messenger reads {read}"
                )
            }
            Self::DestinationDomain { configured, read } => {
                write!(
                    f,
                    "destination_domain is {configured}, the transmitter reads {read}"
                )
            }
            Self::NoLocalMinter => write!(f, "the messenger reports no local minter"),
            Self::MaxAboveBurnLimit { max, limit } => {
                write!(f, "max {max} is above the burn limit {limit}")
            }
            Self::DestinationToken { configured, read } => write!(
                f,
                "destination_token is {configured}, the destination minter maps {read}"
            ),
            Self::MinFeeAboveMaxFee { min_fee, max_fee } => {
                write!(f, "the minimum fee {min_fee} is above max_fee {max_fee}")
            }
            Self::Unreadable(what) => write!(f, "unreadable: {what}"),
        }
    }
}

/// What the reads allow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreBurnVerdict {
    /// Everything agrees: burns may proceed.
    Agrees,
    /// A read failed in transport: no burn this pass, and no `cctp_config`.
    SkipPass(String),
    /// Burns on the target stop and `cctp_config` is raised until a read agrees.
    Mismatch(Vec<CctpMismatch>),
}

impl PreBurnVerdict {
    pub fn may_burn(&self) -> bool {
        matches!(self, Self::Agrees)
    }

    /// The `cctp_config` alert text, when the verdict is a mismatch.
    pub fn alert_detail(&self) -> Option<String> {
        match self {
            Self::Mismatch(m) => Some(
                m.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
            _ => None,
        }
    }
}

/// The pure check of `REQ-SW-16`'s pre-burn reads. `max` is the target's
/// per-sweep maximum (the largest part a burn sends).
pub fn check_pre_burn(cctp: &CctpBurnTarget, max: U256, outcome: &ReadOutcome) -> PreBurnVerdict {
    let reads = match outcome {
        ReadOutcome::Transport(why) => return PreBurnVerdict::SkipPass(why.clone()),
        ReadOutcome::Read(reads) => reads,
    };
    let mut mismatches = Vec::new();
    if reads.source_local_domain != cctp.source_domain {
        mismatches.push(CctpMismatch::SourceDomain {
            configured: cctp.source_domain,
            read: reads.source_local_domain,
        });
    }
    if reads.destination_local_domain != cctp.destination_domain {
        mismatches.push(CctpMismatch::DestinationDomain {
            configured: cctp.destination_domain,
            read: reads.destination_local_domain,
        });
    }
    if reads.local_minter == Address::ZERO {
        mismatches.push(CctpMismatch::NoLocalMinter);
    }
    if max > reads.burn_limit {
        mismatches.push(CctpMismatch::MaxAboveBurnLimit {
            max,
            limit: reads.burn_limit,
        });
    }
    if reads.destination_local_token != cctp.destination_token {
        mismatches.push(CctpMismatch::DestinationToken {
            configured: cctp.destination_token,
            read: reads.destination_local_token,
        });
    }
    let min_fee = reads.min_fee.amount();
    if min_fee > cctp.max_fee {
        mismatches.push(CctpMismatch::MinFeeAboveMaxFee {
            min_fee,
            max_fee: cctp.max_fee,
        });
    }
    if mismatches.is_empty() {
        PreBurnVerdict::Agrees
    } else {
        PreBurnVerdict::Mismatch(mismatches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse_chains_toml, SweepTarget};

    const MINTER: &str = "0x1111111111111111111111111111111111111111";

    fn target() -> SweepTarget {
        let chains = parse_chains_toml(include_str!("../tests/fixtures/cctp_burn/valid.toml"))
            .expect("valid fixture loads");
        chains[0].token_targets.values().next().unwrap().clone()
    }

    fn agreeing(t: &SweepTarget) -> PreBurnReads {
        let c = t.cctp.as_ref().unwrap();
        PreBurnReads {
            source_local_domain: c.source_domain,
            destination_local_domain: c.destination_domain,
            local_minter: MINTER.parse().unwrap(),
            burn_limit: t.max.unwrap() * U256::from(10u8),
            destination_local_token: c.destination_token,
            min_fee: MinFee::Amount(U256::ZERO),
        }
    }

    fn check(t: &SweepTarget, r: PreBurnReads) -> PreBurnVerdict {
        check_pre_burn(
            t.cctp.as_ref().unwrap(),
            t.max.unwrap(),
            &ReadOutcome::Read(r),
        )
    }

    #[test]
    fn req_sw_16_agreeing_reads_allow_burns() {
        let t = target();
        let v = check(&t, agreeing(&t));
        assert_eq!(v, PreBurnVerdict::Agrees);
        assert!(v.may_burn());
        assert_eq!(v.alert_detail(), None);
    }

    #[test]
    fn req_sw_16_a_max_equal_to_the_burn_limit_is_allowed() {
        let t = target();
        let mut r = agreeing(&t);
        r.burn_limit = t.max.unwrap();
        assert_eq!(check(&t, r), PreBurnVerdict::Agrees);
    }

    #[test]
    fn req_sw_16_each_disagreement_stops_burns() {
        let t = target();
        let c = t.cctp.as_ref().unwrap();
        let other: Address = "0x2222222222222222222222222222222222222222"
            .parse()
            .unwrap();
        let cases: Vec<(PreBurnReads, CctpMismatch)> = vec![
            {
                let mut r = agreeing(&t);
                r.source_local_domain = c.source_domain + 1;
                (
                    r,
                    CctpMismatch::SourceDomain {
                        configured: c.source_domain,
                        read: c.source_domain + 1,
                    },
                )
            },
            {
                let mut r = agreeing(&t);
                r.destination_local_domain = 99;
                (
                    r,
                    CctpMismatch::DestinationDomain {
                        configured: c.destination_domain,
                        read: 99,
                    },
                )
            },
            {
                let mut r = agreeing(&t);
                r.local_minter = Address::ZERO;
                (r, CctpMismatch::NoLocalMinter)
            },
            {
                let mut r = agreeing(&t);
                r.burn_limit = t.max.unwrap() - U256::from(1u8);
                (
                    r,
                    CctpMismatch::MaxAboveBurnLimit {
                        max: t.max.unwrap(),
                        limit: t.max.unwrap() - U256::from(1u8),
                    },
                )
            },
            {
                let mut r = agreeing(&t);
                r.destination_local_token = other;
                (
                    r,
                    CctpMismatch::DestinationToken {
                        configured: c.destination_token,
                        read: other,
                    },
                )
            },
            {
                let mut r = agreeing(&t);
                r.destination_local_token = Address::ZERO;
                (
                    r,
                    CctpMismatch::DestinationToken {
                        configured: c.destination_token,
                        read: Address::ZERO,
                    },
                )
            },
            {
                let mut r = agreeing(&t);
                r.min_fee = MinFee::Amount(U256::from(1u8));
                (
                    r,
                    CctpMismatch::MinFeeAboveMaxFee {
                        min_fee: U256::from(1u8),
                        max_fee: U256::ZERO,
                    },
                )
            },
        ];
        for (reads, expected) in cases {
            let v = check(&t, reads);
            assert_eq!(
                v,
                PreBurnVerdict::Mismatch(vec![expected.clone()]),
                "{expected}"
            );
            assert!(!v.may_burn());
            assert!(v.alert_detail().unwrap().contains(&expected.to_string()));
        }
    }

    #[test]
    fn req_sw_16_every_disagreement_is_reported_together() {
        let t = target();
        let mut r = agreeing(&t);
        r.source_local_domain = 1000;
        r.destination_local_domain = 1001;
        r.local_minter = Address::ZERO;
        let PreBurnVerdict::Mismatch(m) = check(&t, r) else {
            panic!("expected a mismatch");
        };
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn req_sw_16_a_reverted_min_fee_reads_as_zero() {
        let t = target();
        let mut r = agreeing(&t);
        r.min_fee = MinFee::Reverted;
        assert_eq!(MinFee::Reverted.amount(), U256::ZERO);
        assert_eq!(check(&t, r), PreBurnVerdict::Agrees);
    }

    #[test]
    fn req_sw_16_a_transport_error_skips_the_pass_without_cctp_config() {
        let t = target();
        let v = check_pre_burn(
            t.cctp.as_ref().unwrap(),
            t.max.unwrap(),
            &ReadOutcome::Transport("timeout".into()),
        );
        assert_eq!(v, PreBurnVerdict::SkipPass("timeout".into()));
        assert!(!v.may_burn());
        assert_eq!(v.alert_detail(), None);
    }
}
