//! `intake_has_metric`: an intake holds a metric that meets every criterion.
//!
//! A metric context is a metric name plus its normalized tag set, with the host as a `host:` tag. Each poll
//! normalizes what the intake's `dump` holds per metric context and type, so a value split across flushes is compared
//! as its total. The step passes once one metric context meets every criterion by itself; contexts are never combined.
//!
//! The step decodes only the metrics that have the name of the criterion, so a metric with another name cannot fail it.
//! The mock intake writes a NaN or an infinite point value as `null`, which no value criterion meets, so a `null` point
//! in a selected metric is an error. To check the finite points of a metric that also has `null` points, set
//! `points: finite`. The step then leaves the `null` points out before it normalizes the metric:
//!
//! ```yaml
//! - step: intake_has_metric
//!   on: intake-agent
//!   name: otlpprobe.mnf.sum_overflow
//!   metric_type: count
//!   value: 5.0e307
//!   points: finite
//!   timeout: 2m
//! ```
//!
//! The options of the step:
//!
//! - `on`: the intake participant.
//! - `name`, `metric_type`, `value`, `tags` and `tags_match`: the criteria. Only `name` is required.
//! - `points`: only `finite`. Leaves out the points whose value is `null`. A selected sketch is an error with it.
//! - `timeout`: how long to wait for a metric that meets the criteria.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tokio::time::{sleep_until, Instant};

use super::intake::metrics::{get_formatted_metric_value, MetricType, NormalizationFailure, NormalizedMetrics};
use super::intake::points::{select_by_name, Points};
use super::intake::{MetricCriteria, TagMatch};
use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::probe::{POLL_INTERVAL, PROBE_TIMEOUT};
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepReport};

/// The operation the step calls on its participant.
const DUMP: &str = "dump";

/// Most metric contexts with the expected name, and most other metric names, a failure message lists.
const MAX_LISTED: usize = 10;

pub(super) struct IntakeHasMetricFactory;

impl StepFactory for IntakeHasMetricFactory {
    fn name(&self) -> &'static str {
        "intake_has_metric"
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let fields: Fields = fields.decode()?;
        if let Some(points) = fields.points.filter(|points| *points != Points::Finite) {
            return Err(format!(
                "'points: {}' is not an option here: a value criterion never meets a point that is null, so the only \
                 option is 'points: finite'",
                points.name()
            ));
        }
        let criteria = MetricCriteria::new(
            fields.name,
            fields.tags,
            fields.tags_match,
            fields.metric_type,
            fields.value,
        )?;
        Ok(Box::new(IntakeHasMetric {
            on: fields.on,
            criteria,
            finite_only: fields.points == Some(Points::Finite),
            timeout: fields.timeout,
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    on: String,
    name: String,
    #[serde(default)]
    metric_type: Option<MetricType>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    tags_match: TagMatch,
    #[serde(default)]
    points: Option<Points>,
    timeout: Timeout,
}

/// Passes once a metric context the intake holds meets every criterion within `timeout`.
#[derive(Debug)]
struct IntakeHasMetric {
    on: String,
    criteria: MetricCriteria,
    /// Whether to leave out the points whose value is `null`, which the mock intake writes for NaN and infinity.
    finite_only: bool,
    timeout: Timeout,
}

/// What the last successful dump held of the metrics that the step selects.
struct Snapshot {
    metrics: NormalizedMetrics,
    failures: Vec<NormalizationFailure>,
    /// The names of the metrics that the step does not select.
    other_names: BTreeSet<String>,
    /// How many points that are null the step left out.
    left_out: usize,
}

#[async_trait]
impl Step for IntakeHasMetric {
    fn name(&self) -> &'static str {
        "intake_has_metric"
    }

    fn needs(&self) -> Vec<Need> {
        vec![Need::Operation(self.on.clone(), DUMP.to_string())]
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let polled = async {
            let handle = cx.handle(&self.on)?;
            // The last dump that succeeded, normalized, and the error of the last dump if that one failed.
            let mut snapshot = None;
            let mut failed;
            loop {
                let limit = PROBE_TIMEOUT.min(cx.deadline.saturating_duration_since(Instant::now()));
                let dumped = handle.op(DUMP, json!(["metrics"]), limit).await.and_then(|dump| {
                    select_by_name(&dump, self.criteria.name(), self.finite_only)
                        .map_err(|e| HandleError::Harness(format!("the dump of '{}' does not decode: {}", self.on, e)))
                });
                match dumped {
                    Ok(selected) => {
                        let (metrics, failures) = NormalizedMetrics::from_stele_metrics(&selected.metrics);
                        if self.criteria.is_met_by(&metrics) {
                            let message =
                                format!("'{}' holds a metric matching {}.", self.on, self.criteria.describe());
                            return Ok(StepReport {
                                status: StepStatus::Passed,
                                message,
                            });
                        }
                        snapshot = Some(Snapshot {
                            metrics,
                            failures,
                            other_names: selected.other_names,
                            left_out: selected.left_out,
                        });
                        failed = None;
                    }
                    Err(e) => failed = Some(e),
                }
                // A dump started just before the deadline would only time out.
                let next = Instant::now() + POLL_INTERVAL;
                if next >= cx.deadline {
                    break;
                }
                sleep_until(next).await;
            }
            let summary = format!(
                "No metric matching {} reached '{}' within {}.",
                self.criteria.describe(),
                self.on,
                self.timeout.text
            );
            match (snapshot, failed) {
                (Some(snapshot), failed) => {
                    let mut message = summary;
                    if let Some(e) = failed {
                        let _ = write!(message, "\nThe last dump failed: {}", e);
                    }
                    self.describe(&snapshot, &mut message);
                    Ok(StepReport {
                        status: StepStatus::Failed,
                        message,
                    })
                }
                (None, Some(HandleError::Harness(e))) => {
                    Err(HandleError::Harness(format!("{} No dump succeeded: {}", summary, e)))
                }
                (None, Some(HandleError::Software(e))) => {
                    Err(HandleError::Software(format!("{} No dump succeeded: {}", summary, e)))
                }
                (None, None) => Err(HandleError::Harness(format!("{} No dump completed.", summary))),
            }
        };
        polled.await.unwrap_or_else(stopped)
    }
}

impl IntakeHasMetric {
    /// Lists, into `out`, the contexts with the expected name and why each fails, or else the other names observed.
    fn describe(&self, snapshot: &Snapshot, out: &mut String) {
        let name = self.criteria.name();
        let mut candidates: Vec<String> = snapshot
            .metrics
            .metrics()
            .iter()
            .map(|metric| {
                format!(
                    "{} ({}): {} from {} point(s); fails {}",
                    metric.context(),
                    metric.value_type(),
                    get_formatted_metric_value(metric.normalized_value()),
                    metric.raw_values().len(),
                    self.criteria
                        .mismatch(metric)
                        .map(|mismatch| self.criteria.describe_mismatch(mismatch, metric))
                        .unwrap_or_default()
                )
            })
            .chain(snapshot.failures.iter().map(|failure| {
                format!(
                    "{} ({}): fails normalization: {:#}",
                    failure.context, failure.metric_type, failure.error
                )
            }))
            .collect();
        candidates.sort();
        if snapshot.left_out > 0 {
            let _ = write!(
                out,
                "\nThe step left out {} point(s) of '{}' that are null.",
                snapshot.left_out, name
            );
        }
        if candidates.is_empty() {
            let listed: Vec<&str> = snapshot
                .other_names
                .iter()
                .take(MAX_LISTED)
                .map(String::as_str)
                .collect();
            let _ = write!(
                out,
                "\nNo context named '{}'. Other names ({}): {}",
                name,
                snapshot.other_names.len(),
                listed.join(", ")
            );
            return;
        }
        let _ = write!(out, "\nContexts named '{}' ({}):", name, candidates.len());
        for candidate in candidates.iter().take(MAX_LISTED) {
            let _ = write!(out, "\n  - {}", candidate);
        }
        if candidates.len() > MAX_LISTED {
            let _ = write!(out, "\n  (+{} more)", candidates.len() - MAX_LISTED);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::scripted::{observation, run, Scripted, DUMP_FILE};
    use super::*;

    const FIELDS: &str = "{on: app, name: app.count, metric_type: count, value: 3, timeout: 2s}";

    #[tokio::test(start_paused = true)]
    async fn no_matching_metric_fails_and_a_dump_that_fails_errors() {
        let other = json!({"metrics": [{
            "context": {"name": "app.count", "tags": []},
            "values": [[1, {"mtype": "Count", "value": 2.0}]],
        }]})
        .to_string();
        let holds_another = Scripted {
            files: [(DUMP_FILE, Ok(other.as_bytes().to_vec()))].into(),
            ..Scripted::default()
        };
        let report = run(&IntakeHasMetricFactory, FIELDS, &holds_another, &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("fails value"), "{}", report.message);

        let unreachable = Scripted {
            files: [(
                DUMP_FILE,
                Err(HandleError::Harness("Docker refused the exec".to_string())),
            )]
            .into(),
            ..Scripted::default()
        };
        let report = run(&IntakeHasMetricFactory, FIELDS, &unreachable, &observation()).await;
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert!(report.message.contains("Docker refused the exec"), "{}", report.message);
    }

    /// A dump that has the metrics `items` as the mock intake writes them: a NaN or an infinity is `null`.
    fn dump_of(items: serde_json::Value) -> Scripted {
        Scripted {
            files: [(DUMP_FILE, Ok(json!({"metrics": items}).to_string().into_bytes()))].into(),
            ..Scripted::default()
        }
    }

    /// The dump of an Agent that sent a metric with a finite and a non-finite point, and a gauge that is non-finite.
    fn contaminated() -> Scripted {
        dump_of(json!([
            {
                "context": {"name": "app.count", "tags": []},
                "values": [[1, {"mtype": "Count", "value": 3.0}]],
            },
            {
                "context": {"name": "app.gauge", "tags": []},
                "values": [[1, {"mtype": "Gauge", "value": null}]],
            },
            {
                "context": {"name": "app.mixed", "tags": []},
                "values": [[1, {"mtype": "Count", "value": null}], [2, {"mtype": "Count", "value": 5.0}]],
            },
        ]))
    }

    #[tokio::test(start_paused = true)]
    async fn a_finite_metric_passes_next_to_a_metric_with_a_null_point() {
        let report = run(&IntakeHasMetricFactory, FIELDS, &contaminated(), &observation()).await;

        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn a_selected_null_point_errors_and_says_how_to_check_the_finite_points() {
        let fields = "{on: app, name: app.mixed, metric_type: count, value: 5, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;

        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert!(
            report
                .message
                .contains("the metric 'app.mixed' has a point whose value is null"),
            "{}",
            report.message
        );
        assert!(report.message.contains("`points: finite`"), "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn finite_points_checks_the_finite_points_of_a_metric_that_also_has_a_null_point() {
        let fields = "{on: app, name: app.mixed, metric_type: count, value: 5, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);

        // The value criterion applies to the finite points only, so it can still fail.
        let fields = "{on: app, name: app.mixed, metric_type: count, value: 6, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("fails value"), "{}", report.message);
        assert!(
            report
                .message
                .contains("left out 1 point(s) of 'app.mixed' that are null"),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn finite_points_does_not_make_a_metric_of_only_null_points_meet_a_criterion() {
        let fields = "{on: app, name: app.gauge, metric_type: gauge, value: 1, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;

        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("No context named 'app.gauge'"),
            "{}",
            report.message
        );
    }

    #[test]
    fn only_finite_is_a_class_of_points_here() {
        for points in ["non_finite", "any"] {
            let fields = format!("{{on: app, name: app.count, points: {}, timeout: 2s}}", points);
            let fields = StepFields::of(serde_saphyr::from_str(&fields).unwrap());
            let error = IntakeHasMetricFactory.build(&fields).unwrap_err();
            assert!(error.contains("is not an option here"), "{}", error);
        }
    }
}
