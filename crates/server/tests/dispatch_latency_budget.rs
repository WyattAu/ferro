//! Handler-dispatch latency budget gate (audit 2026-12-09).
//!
//! Drives in-process requests through the full middleware stack via
//! `build_router`, then checks the lock-free percentile-kit dispatch
//! window (crates/server/src/profiler.rs) against the committed
//! `percentile-budgets.toml` — the budget-gated P50/P99/P99.9 tail
//! proof ferro previously lacked (profiler percentiles + criterion
//! benches existed, but nothing ever gated them).

use axum::body::Body;
use axum::http::Request;
use ferro_server::{AppState, build_router};
use percentile_kit::PercentileTracker;
use serde::Deserialize;
use tower::ServiceExt;

/// One committed dispatch budget (percentile-budgets.toml). Local
/// schema — unlike kestrel's criterion-output gate, the observed values
/// here come from the runtime tracker, so P99.9 is first-class.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchBudget {
    /// Measured path (informational; matched by the dispatch window).
    metric: String,
    /// Ceiling for the median, milliseconds.
    p50: Option<f64>,
    /// Ceiling for P99, milliseconds.
    p99: Option<f64>,
    /// Ceiling for P99.9, milliseconds.
    p999: Option<f64>,
    /// Allowed excess over any gated ceiling, in percent.
    max_regression_pct: f64,
}

#[derive(Debug, Deserialize)]
struct BudgetsFile {
    budget: Vec<DispatchBudget>,
}

/// Gated tiers: (name, budget field, tracker read).
fn gated_tiers(
    budget: &DispatchBudget,
    tracker: &PercentileTracker<16_384>,
) -> Vec<(&'static str, Option<f64>, Option<f64>)> {
    vec![
        ("p50", budget.p50, tracker.p50()),
        ("p99", budget.p99, tracker.p99()),
        ("p999", budget.p999, tracker.p999()),
    ]
}

/// Enough samples for a nearest-rank P99.9 read to be meaningful
/// (percentile-kit: below ~1,000 samples the read degenerates to max).
const REQUESTS: usize = 2_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_dispatch_latency_within_committed_budgets() {
    let app = build_router(AppState::in_memory());

    // Warm the per-request machinery (router tables, pools) so the
    // measured window is dispatch cost, not first-touch setup.
    for _ in 0..50 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("in-memory dispatch");
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    let tracker = ferro_server::profiler::dispatch_latency();
    let before = tracker.count();
    for _ in 0..REQUESTS {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("in-memory dispatch");
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }
    let recorded = tracker.count() - before;
    assert!(
        recorded >= REQUESTS,
        "dispatch middleware must record every request: {recorded} < {REQUESTS}"
    );

    println!(
        "dispatch latency:\n{}",
        ferro_server::profiler::dispatch_latency_report()
    );

    let raw = include_str!("../../../percentile-budgets.toml");
    let file: BudgetsFile = toml::from_str(raw).expect("percentile-budgets.toml parses");
    assert!(!file.budget.is_empty(), "at least one [[budget]] entry");
    for budget in &file.budget {
        for (tier, ceiling, observed) in gated_tiers(budget, tracker) {
            if let (Some(ceiling), Some(observed)) = (ceiling, observed) {
                let limit = ceiling * (1.0 + budget.max_regression_pct / 100.0);
                assert!(
                    observed <= limit,
                    "{} {} = {observed:.3}ms exceeds the committed budget \
                     {ceiling:.3}ms (+{}%) — the dispatch path regressed",
                    budget.metric,
                    tier,
                    budget.max_regression_pct
                );
            }
        }
    }
}

/// The committed budgets parse and gate at least one percentile — so a
/// typo'd key (deny_unknown_fields) or an empty file fails here, in
/// plain `cargo test`, before any latency assertion runs.
#[test]
fn committed_budgets_parse_and_gate_tiers() {
    let raw = include_str!("../../../percentile-budgets.toml");
    let file: BudgetsFile = toml::from_str(raw).expect("percentile-budgets.toml parses");
    assert!(
        file.budget
            .iter()
            .any(|b| b.p50.is_some() || b.p99.is_some() || b.p999.is_some()),
        "at least one budget gates a percentile"
    );
    for b in &file.budget {
        assert!(!b.metric.is_empty(), "metric is named");
        assert!(
            b.max_regression_pct.is_finite() && b.max_regression_pct >= 0.0,
            "`{}` has a sane max_regression_pct",
            b.metric
        );
    }
}

/// Sanity for the tier reader: a budget breach beyond the allowance
/// fails, at-budget passes — without needing the live router.
#[test]
fn tier_gate_math_fails_on_breach() {
    let tracker = PercentileTracker::<16_384>::new();
    for i in 0..1_000u64 {
        tracker.record((10 + i % 5) as f64);
    }
    let budget = DispatchBudget {
        metric: "probe".into(),
        p50: Some(5.0),
        p99: None,
        p999: None,
        max_regression_pct: 10.0,
    };
    let (_, ceiling, observed) = gated_tiers(&budget, &tracker)
        .into_iter()
        .find(|(tier, _, _)| *tier == "p50")
        .expect("p50 tier present");
    let observed = observed.expect("probe tracker has samples");
    let limit = ceiling.expect("p50 budgeted") * 1.10;
    assert!(observed > limit, "probe setup must breach: {observed} vs {limit}");

    let generous = DispatchBudget {
        metric: "probe".into(),
        p50: Some(3_600.0),
        p99: None,
        p999: None,
        max_regression_pct: 10.0,
    };
    let (_, ceiling, observed) = gated_tiers(&generous, &tracker)
        .into_iter()
        .find(|(tier, _, _)| *tier == "p50")
        .expect("p50 tier present");
    let observed = observed.expect("probe tracker has samples");
    let limit = ceiling.expect("p50 budgeted") * 1.10;
    assert!(observed <= limit, "generous ceiling must pass");
}
