//! 合成逻辑回合的 ledger 状态回归；实送证据另由 TCP 夹具取得。

use super::*;
#[cfg(test)]
use std::sync::Barrier;

const ORIGIN: &str = "http://127.0.0.1:18080";
const TARGET: &str = "http://127.0.0.1:18080/v1/responses";
const BODY: &[u8] = br#"{"model":"synthetic","max_output_tokens":7}"#;
const ROOM: AttemptTotals = AttemptTotals {
    requests: 4,
    input_tokens: 4096,
    output_tokens: 28,
    cost_microusd: 8192,
};
const ROUTE: TurnRouteBinding<&str> = TurnRouteBinding {
    agent_id: "fixture",
    provider_id: "provider",
    route_id: "provider:synthetic",
    inbound_protocol: Protocol::OpenAiResponses,
};

fn scoped(
    logical_limit: usize,
    limits: AttemptTotals,
) -> Result<QualificationBudget, &'static str> {
    QualificationBudget::new_synthetic_turn_scoped(
        ORIGIN,
        limits,
        SyntheticWire::Responses,
        "synthetic",
        logical_limit,
        TurnRouteBinding {
            agent_id: ROUTE.agent_id.into(),
            provider_id: ROUTE.provider_id.into(),
            route_id: ROUTE.route_id.into(),
            inbound_protocol: ROUTE.inbound_protocol,
        },
    )
}

fn key(thread: u64, turn: u64) -> TurnKey {
    TurnKey { thread, turn }
}

fn reserve<'a>(
    budget: &QualificationBudget,
    proof: Option<&TurnProof>,
    route: Option<TurnRouteBinding<&'a str>>,
) -> Result<Option<QualificationAttempt>, Rejection> {
    budget.reserve_for_send_scoped(TARGET, &Method::POST, BODY, proof, route)
}

fn measure(attempt: QualificationAttempt) {
    attempt.finish_json(
        &serde_json::to_vec(&serde_json::json!({
            "object": "response", "status": "completed", "model": "synthetic",
            "usage": {"input_tokens": BODY.len(), "output_tokens": 2}
        }))
        .unwrap(),
    );
}

#[test]
fn turn_r40_only_one_thread_wins_the_last_logical_slot() {
    let budget = scoped(2, ROOM).unwrap();
    drop(budget.begin_turn(key(1, 1)).unwrap());
    let start = Barrier::new(3);
    std::thread::scope(|scope| {
        let contest = |thread| {
            let (start, budget) = (&start, &budget);
            scope.spawn(move || {
                start.wait();
                budget.begin_turn(key(thread, 1))
            })
        };
        let first = contest(2);
        let second = contest(3);
        start.wait();
        let mut grants = 0;
        let mut limits = 0;
        for result in [first.join().unwrap(), second.join().unwrap()] {
            match result {
                Ok(lease) => {
                    assert_eq!(lease.ordinal(), 2);
                    grants += 1;
                }
                Err(TurnRejection::Limit) => limits += 1,
                Err(_) => panic!("unexpected admission rejection"),
            }
        }
        assert_eq!((grants, limits), (1, 1));
    });
    assert_eq!(budget.logical_turns(), Some(2));
    assert_eq!(budget.totals(), AttemptTotals::default());
}

#[test]
fn turn_r40_thread_conflicts_do_not_consume_or_block_other_threads() {
    let budget = scoped(4, ROOM).unwrap();
    for invalid in [key(0, 1), key(1, 0)] {
        assert_eq!(
            budget.begin_turn(invalid).err(),
            Some(TurnRejection::Ticket)
        );
    }
    let first = budget.begin_turn(key(1, 1)).unwrap();
    assert_eq!(first.ordinal(), 1);
    for conflict in [key(1, 1), key(1, 2)] {
        assert_eq!(
            budget.begin_turn(conflict).err(),
            Some(TurnRejection::Conflict)
        );
    }
    let other = budget.begin_turn(key(2, 1)).unwrap();
    assert_eq!(other.ordinal(), 2);
    assert!(other.proof() != first.proof());
    assert_eq!(first.proof().0.get_version(), Some(uuid::Version::Random));
    assert!(format!("{:?}", first.proof()) == "<redacted>");
    drop(first);
    assert_eq!(
        budget.begin_turn(key(1, 1)).err(),
        Some(TurnRejection::Conflict)
    );
    let next = budget.begin_turn(key(1, 2)).unwrap();
    assert_eq!(next.ordinal(), 3);
    assert_eq!(budget.logical_turns(), Some(3));
    assert_eq!(budget.totals(), AttemptTotals::default());
}

#[test]
fn turn_r40_constructor_and_permanent_logical_upper_bound() {
    for invalid in [0, 13] {
        assert!(scoped(invalid, ROOM).is_err());
    }
    for requests in [0, 49] {
        assert!(scoped(12, AttemptTotals { requests, ..ROOM }).is_err());
    }
    let legacy = QualificationBudget::new_synthetic_settled(
        ORIGIN,
        ROOM,
        SyntheticWire::Responses,
        "synthetic",
    )
    .unwrap();
    assert_eq!(legacy.logical_turns(), None);
    assert_eq!(
        legacy.begin_turn(key(1, 1)).err(),
        Some(TurnRejection::Closed)
    );

    let budget = scoped(12, ROOM).unwrap();
    for ordinal in 1..=12 {
        let lease = budget.begin_turn(key(1, ordinal as u64)).unwrap();
        assert_eq!(lease.ordinal(), ordinal);
    }
    assert_eq!(
        budget.begin_turn(key(1, 13)).err(),
        Some(TurnRejection::Limit)
    );
    assert_eq!(budget.logical_turns(), Some(12));
    assert_eq!(budget.totals(), AttemptTotals::default());
}

#[test]
fn turn_r40_control_rejection_codes_are_fixed() {
    for (reason, code) in [
        (TurnRejection::Closed, "qualification_turn_closed"),
        (TurnRejection::Conflict, "qualification_turn_conflict"),
        (TurnRejection::Limit, "qualification_turn_limit"),
        (
            TurnRejection::AttemptLimit,
            "qualification_turn_attempt_limit",
        ),
        (TurnRejection::Ticket, "qualification_turn_ticket"),
    ] {
        assert!(serde_json::to_value(reason).unwrap() == code);
    }
}

#[test]
fn turn_r40_each_exhausted_attempt_dimension_blocks_new_grants_in_order() {
    let input = BODY.len() as u64;
    let cost = 2 * input + 3 * 7;
    for limits in [
        AttemptTotals {
            requests: 1,
            ..ROOM
        },
        AttemptTotals {
            input_tokens: input,
            ..ROOM
        },
        AttemptTotals {
            output_tokens: 7,
            ..ROOM
        },
        AttemptTotals {
            cost_microusd: cost,
            ..ROOM
        },
    ] {
        for logical_limit in [1, 2] {
            let budget = scoped(logical_limit, limits).unwrap();
            let live = budget.begin_turn(key(1, 1)).unwrap();
            let attempt = reserve(&budget, Some(live.proof()), Some(ROUTE))
                .unwrap()
                .unwrap();
            measure(attempt);
            assert_eq!(
                budget.begin_turn(key(1, 2)).err(),
                Some(TurnRejection::Conflict)
            );
            assert_eq!(
                budget.begin_turn(key(2, 1)).err(),
                Some(if logical_limit == 1 {
                    TurnRejection::Limit
                } else {
                    TurnRejection::AttemptLimit
                })
            );
            budget.cancel();
            assert_eq!(
                budget.begin_turn(key(1, 1)).err(),
                Some(TurnRejection::Closed)
            );
            assert_eq!(budget.logical_turns(), Some(1));
            assert_eq!(budget.totals(), AttemptTotals::synthetic(input, 7).unwrap());
        }
    }
}

#[test]
fn turn_r40_send_facade_cannot_skip_proof_or_any_route_component() {
    let budget = scoped(2, ROOM).unwrap();
    let live = budget.begin_turn(key(1, 1)).unwrap();
    assert_eq!(
        budget.reserve_for_send(TARGET, &Method::POST, BODY).err(),
        Some(Rejection::TurnRequired)
    );
    for mismatched in [
        None,
        Some(TurnRouteBinding {
            agent_id: "other",
            ..ROUTE
        }),
        Some(TurnRouteBinding {
            provider_id: "other",
            ..ROUTE
        }),
        Some(TurnRouteBinding {
            route_id: "other",
            ..ROUTE
        }),
        Some(TurnRouteBinding {
            inbound_protocol: Protocol::OpenAiChat,
            ..ROUTE
        }),
    ] {
        assert_eq!(
            reserve(&budget, Some(live.proof()), mismatched).err(),
            Some(Rejection::TurnRequired)
        );
    }
    assert_eq!(budget.totals(), AttemptTotals::default());
    assert!(budget.settlements().is_empty());
}

#[test]
fn turn_r40_late_settlement_preserves_original_turn_and_never_reopens_r38_fences() {
    for canceled in [false, true] {
        let budget = scoped(4, ROOM).unwrap();
        let old = budget.begin_turn(key(1, 1)).unwrap();
        let late = reserve(&budget, Some(old.proof()), Some(ROUTE))
            .unwrap()
            .unwrap();
        let rows = budget.settlements();
        assert_eq!(
            (rows[0].turn_sequence, rows[0].outcome),
            (Some(1), SettlementOutcome::Pending)
        );
        drop(old);
        let active = budget.begin_turn(key(1, 2)).unwrap();
        let other = reserve(&budget, Some(active.proof()), Some(ROUTE))
            .unwrap()
            .unwrap();
        if canceled {
            budget.cancel();
            measure(other);
        } else {
            drop(other);
        }
        let fence = || {
            if canceled {
                Rejection::Canceled
            } else {
                Rejection::MeasurementUnknown
            }
        };
        assert_eq!(
            budget.begin_turn(key(2, 1)).err(),
            Some(TurnRejection::Closed)
        );
        assert_eq!(
            reserve(&budget, Some(active.proof()), Some(ROUTE)).err(),
            Some(fence())
        );
        assert_eq!(
            budget.reserve_for_send(TARGET, &Method::POST, BODY).err(),
            Some(fence())
        );
        assert_eq!(budget.logical_turns(), Some(2));
        // 原 attempt 在旧回合关闭、另一个回合获准及整批封闭后才完成。
        measure(late);
        assert_eq!(
            budget.begin_turn(key(2, 1)).err(),
            Some(TurnRejection::Closed)
        );
        assert_eq!(
            reserve(&budget, Some(active.proof()), Some(ROUTE)).err(),
            Some(fence())
        );
        let rows = budget.settlements();
        let measured =
            SettlementOutcome::Measured(AttemptTotals::synthetic(BODY.len() as u64, 2).unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].turn_sequence, rows[0].outcome),
            (Some(1), measured)
        );
        assert_eq!(
            (rows[1].turn_sequence, rows[1].outcome),
            (
                Some(2),
                if canceled {
                    measured
                } else {
                    SettlementOutcome::Unknown
                }
            )
        );
        let reserved = AttemptTotals::synthetic(BODY.len() as u64, 7).unwrap();
        assert_eq!(budget.totals(), reserved.checked_add(reserved).unwrap());
        assert_eq!(budget.logical_turns(), Some(2));
        if !canceled {
            budget.cancel();
            assert_eq!(
                reserve(&budget, None, None).err(),
                Some(Rejection::Canceled)
            );
        }
    }
}
