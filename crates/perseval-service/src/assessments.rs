use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use perseval_model_runtime::{
    TASK_COMPLETION_ONNX_RUNTIME_VERSION, TERMINAL_PROOF_INPUT_SCHEMA_VERSION,
    TERMINAL_PROOF_ONNX_RUNTIME_VERSION, TaskCompletionLabelV1, TaskCompletionOnnxRuntime,
    TerminalProofDecisionV1, TerminalProofLabelV1, TerminalProofOnnxRuntime,
};
use perseval_store::{
    AssessmentCommitV1, AssessmentItemStatusV1, ClaimedAssessmentItemV1,
    TaskCompletionReleaseConfigV1, WorkspaceStore,
};
use traces_to_evals::learned::{CompactTaskCompletionProjector, TaskCompletionTokenCounter};
use traces_to_evals::{
    CompactTaskCompletionVariantV1, EvaluationCriterionV1, EvaluationEvidenceCatalogV1,
    EvaluationEvidenceCitationV1, EvaluationImplementationV1, EvaluatorReleaseSpecV1,
    LEARNED_EVALUATION_SCHEMA_VERSION, LearnedAbstentionReasonV1, LearnedEvaluationV1,
    LearnedVerdictV1, OpenAiTaskCompletionEvaluator, ProviderExecutionFailureV1,
    ProviderExecutionStageV1, ProviderResponseEnvelopeV1, TaskCompletionExecutionV1,
    TaskCompletionProjectionV1, TaskCompletionTraceFactV1, TraceContextBindingV1, TraceFactActorV1,
    TraceFactKindV1, TraceFactStatusV1,
};

use crate::config::AssessmentConfig;

/// Secret-free identity of the exact local model that passed startup
/// verification, including its calibrated decision boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalTaskCompletionModelV1 {
    pub model_id: String,
    pub model_artifact_id: String,
    pub tokenizer_artifact_id: String,
    pub feature_schema_id: String,
    pub projector_version: String,
    pub runtime_version: String,
    pub calibration_version: String,
    pub threshold_complete: f32,
    pub certification_scope: Option<String>,
    pub unseen_source_certified: bool,
}

/// Execution seam implemented by task-specific vertical slices. The worker owns
/// durable scheduling only; evaluator algorithms remain in `traces-to-evals`.
pub trait LearnedAssessmentExecutor: Send + Sync + 'static {
    fn estimated_cost_micros(&self, claim: Option<&ClaimedAssessmentItemV1>) -> u64;
    fn execute(&self, claim: &ClaimedAssessmentItemV1) -> AssessmentCommitV1;
}

/// PV-01's safe production executor. It never calls a provider. It records why a
/// task-specific evaluator cannot run; PV-02 installs the first real executor.
#[derive(Debug, Default)]
pub struct FoundationAssessmentExecutor;

impl LearnedAssessmentExecutor for FoundationAssessmentExecutor {
    fn estimated_cost_micros(&self, _claim: Option<&ClaimedAssessmentItemV1>) -> u64 {
        0
    }

    fn execute(&self, claim: &ClaimedAssessmentItemV1) -> AssessmentCommitV1 {
        if let Some(status @ AssessmentItemStatusV1::BudgetBlocked) = claim.preflight_status {
            return non_executable_commit(status, "Project daily assessment budget is exhausted.");
        }
        if claim.context_release_id.is_none() {
            return abstention_commit(
                claim,
                AssessmentItemStatusV1::Abstained,
                LearnedAbstentionReasonV1::ContextUnresolved,
                "No reviewed agent specification resolves to this exact trace revision.",
            );
        }
        abstention_commit(
            claim,
            AssessmentItemStatusV1::ProviderUnavailable,
            LearnedAbstentionReasonV1::ProviderUnavailable,
            "The assessment runtime is ready, but no task-specific learned evaluator is installed.",
        )
    }
}

pub trait TaskCompletionEvaluationRunner: Send + Sync + 'static {
    fn evaluate(
        &self,
        evaluator_release: EvaluatorReleaseSpecV1,
        config: &TaskCompletionReleaseConfigV1,
        projection: &TaskCompletionProjectionV1,
        binding: &TraceContextBindingV1,
    ) -> anyhow::Result<TaskCompletionExecutionV1>;
}

pub struct OpenAiTaskCompletionRunner {
    runtime: tokio::runtime::Runtime,
}

impl OpenAiTaskCompletionRunner {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name("perseval-task-completion-provider")
                .build()?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("OpenAI provider credentials are not configured")]
struct MissingOpenAiApiKey;

impl TaskCompletionEvaluationRunner for OpenAiTaskCompletionRunner {
    fn evaluate(
        &self,
        evaluator_release: EvaluatorReleaseSpecV1,
        config: &TaskCompletionReleaseConfigV1,
        projection: &TaskCompletionProjectionV1,
        binding: &TraceContextBindingV1,
    ) -> anyhow::Result<TaskCompletionExecutionV1> {
        if std::env::var("OPENAI_API_KEY")
            .ok()
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(MissingOpenAiApiKey.into());
        }
        let evaluator = OpenAiTaskCompletionEvaluator::from_env(
            config.requested_model.clone(),
            evaluator_release,
        )?;
        self.runtime
            .block_on(evaluator.evaluate(projection, binding))
    }
}

struct RuntimeTokenCounter<'a>(&'a TaskCompletionOnnxRuntime);

impl TaskCompletionTokenCounter for RuntimeTokenCounter<'_> {
    fn tokenizer_id(&self) -> &str {
        self.0
            .manifest()
            .tokenizer_file
            .as_ref()
            .map_or("missing-tokenizer", |file| file.sha256.as_str())
    }

    fn count_tokens(&self, text: &str) -> Result<u32, String> {
        self.0.count_tokens(text).map_err(|error| error.to_string())
    }
}

struct TerminalProofTokenCounter<'a>(&'a TerminalProofOnnxRuntime);

impl TaskCompletionTokenCounter for TerminalProofTokenCounter<'_> {
    fn tokenizer_id(&self) -> &str {
        self.0.manifest().tokenizer_file.sha256.as_str()
    }

    fn count_tokens(&self, text: &str) -> Result<u32, String> {
        self.0.count_tokens(text).map_err(|error| error.to_string())
    }
}

/// Local task-completion execution uses the same immutable release and
/// assessment commit path as the cloud judge. Only inference is different.
pub struct LocalOnnxTaskCompletionRunner {
    runtime: Mutex<TaskCompletionOnnxRuntime>,
    projector: CompactTaskCompletionProjector,
}

impl LocalOnnxTaskCompletionRunner {
    pub fn load(artifact_dir: &Path) -> anyhow::Result<Self> {
        let runtime = TaskCompletionOnnxRuntime::load(artifact_dir)?;
        if runtime.manifest().tokenizer_file.is_none() {
            anyhow::bail!(
                "the local task-completion artifact must include a tokenizer for compact projection"
            );
        }
        Ok(Self {
            runtime: Mutex::new(runtime),
            projector: CompactTaskCompletionProjector::default(),
        })
    }

    fn model(&self) -> LocalTaskCompletionModelV1 {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let manifest = runtime.manifest();
        LocalTaskCompletionModelV1 {
            model_id: manifest.model_id.clone(),
            model_artifact_id: manifest.model_file.sha256.clone(),
            tokenizer_artifact_id: manifest
                .tokenizer_file
                .as_ref()
                .expect("tokenizer verified while loading local runner")
                .sha256
                .clone(),
            feature_schema_id: manifest.lineage.feature_set_version.clone(),
            projector_version: manifest.lineage.projector_version.clone(),
            runtime_version: TASK_COMPLETION_ONNX_RUNTIME_VERSION.into(),
            calibration_version: manifest.calibration.version.clone(),
            threshold_complete: manifest.calibration.threshold_complete,
            certification_scope: None,
            unseen_source_certified: false,
        }
    }
}

impl TaskCompletionEvaluationRunner for LocalOnnxTaskCompletionRunner {
    fn evaluate(
        &self,
        evaluator_release: EvaluatorReleaseSpecV1,
        _config: &TaskCompletionReleaseConfigV1,
        projection: &TaskCompletionProjectionV1,
        binding: &TraceContextBindingV1,
    ) -> anyhow::Result<TaskCompletionExecutionV1> {
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| anyhow::anyhow!("local task-completion runtime lock is poisoned"))?;
        runtime.bind_to_release(&evaluator_release)?;
        let compact = self.projector.project(
            projection,
            CompactTaskCompletionVariantV1::Complete,
            &RuntimeTokenCounter(&runtime),
        )?;
        if compact.projector_version != runtime.manifest().lineage.projector_version {
            anyhow::bail!(
                "verified model artifact was trained for projector {}, but runtime produced {}",
                runtime.manifest().lineage.projector_version,
                compact.projector_version
            );
        }
        let decision = runtime.decide_projection(&compact)?;
        let probability = f64::from(decision.calibrated_probability_complete);
        let (verdict, label) = match decision.label {
            TaskCompletionLabelV1::Complete => (LearnedVerdictV1::Pass, "complete"),
            TaskCompletionLabelV1::Incomplete => (LearnedVerdictV1::Fail, "incomplete"),
        };
        let cited_fact = compact
            .facts
            .iter()
            .filter(|fact| {
                projection
                    .evidence_catalog
                    .entries
                    .contains_key(&fact.evidence_key)
            })
            .min_by_key(|fact| local_evidence_priority(decision.label, fact));
        let explanation = local_decision_explanation(decision.label, cited_fact);
        let evidence = cited_fact
            .and_then(|fact| {
                projection
                    .evidence_catalog
                    .entries
                    .get(&fact.evidence_key)
                    .map(|record| EvaluationEvidenceCitationV1 {
                        evidence_key: fact.evidence_key.clone(),
                        evidence_kind: record.evidence_kind,
                        location: record.location.clone(),
                        criterion_id: None,
                    })
            })
            .into_iter()
            .collect();
        let evaluation = LearnedEvaluationV1 {
            schema_version: LEARNED_EVALUATION_SCHEMA_VERSION.into(),
            evaluator_release_id: evaluator_release.release_id()?,
            target_key: projection.target_key.clone(),
            target_revision: projection.target_revision.clone(),
            trace_context_binding_id: binding.binding_id()?,
            projection_hash: projection.projection_hash.clone(),
            verdict,
            label: Some(label.into()),
            score: Some(probability),
            model_reported_confidence: Some(probability.max(1.0 - probability)),
            explanation,
            evidence,
            criteria: Vec::new(),
            abstention_reason: None,
        };
        evaluation.validate_against(&projection.evidence_catalog)?;
        Ok(TaskCompletionExecutionV1 {
            evaluation,
            provider: None,
        })
    }
}

/// Certified local route for proof-bearing terminal, browser, and embodied
/// traces. The model judges each declared requirement; Rust only routes,
/// aggregates, and applies the frozen selective policy.
pub struct TerminalProofTaskCompletionRunner {
    runtime: Mutex<TerminalProofOnnxRuntime>,
    projector: CompactTaskCompletionProjector,
}

impl TerminalProofTaskCompletionRunner {
    pub fn load(artifact_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            runtime: Mutex::new(TerminalProofOnnxRuntime::load(artifact_dir)?),
            projector: CompactTaskCompletionProjector::default(),
        })
    }

    fn model(&self) -> LocalTaskCompletionModelV1 {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let manifest = runtime.manifest();
        let policy = &runtime.calibration().selected_policy;
        LocalTaskCompletionModelV1 {
            model_id: manifest.model_id.clone(),
            model_artifact_id: manifest.model_file.sha256.clone(),
            tokenizer_artifact_id: manifest.tokenizer_file.sha256.clone(),
            feature_schema_id: TERMINAL_PROOF_INPUT_SCHEMA_VERSION.into(),
            projector_version: self.projector.projector_version.clone(),
            runtime_version: TERMINAL_PROOF_ONNX_RUNTIME_VERSION.into(),
            calibration_version: runtime.calibration().version.clone(),
            threshold_complete: policy.verdict_confidence_threshold,
            certification_scope: Some(runtime.calibration().certification.scope.clone()),
            unseen_source_certified: runtime.calibration().certification.unseen_source_certified,
        }
    }
}

impl TaskCompletionEvaluationRunner for TerminalProofTaskCompletionRunner {
    fn evaluate(
        &self,
        evaluator_release: EvaluatorReleaseSpecV1,
        _config: &TaskCompletionReleaseConfigV1,
        projection: &TaskCompletionProjectionV1,
        binding: &TraceContextBindingV1,
    ) -> anyhow::Result<TaskCompletionExecutionV1> {
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal-proof runtime lock is poisoned"))?;
        runtime.bind_to_release(&evaluator_release)?;
        let compact = self.projector.project(
            projection,
            CompactTaskCompletionVariantV1::Complete,
            &TerminalProofTokenCounter(&runtime),
        )?;
        let evidence_text = terminal_proof_evidence(&compact.facts);
        let proof_fact = compact
            .facts
            .iter()
            .filter(|fact| terminal_proof_receipt(fact))
            .min_by_key(|fact| terminal_proof_fact_priority(fact));
        let Some(proof_fact) = proof_fact else {
            return terminal_proof_abstention(
                evaluator_release.release_id()?,
                projection,
                binding,
                "Perseval could not find a post-action verifier receipt in this trace.",
                LearnedAbstentionReasonV1::EvidenceInsufficient,
            );
        };

        let requirements = terminal_requirements(projection, &compact.goal.primary_request);
        let decisions = requirements
            .iter()
            .map(|requirement| {
                runtime
                    .decide_text_pair(&requirement.model_text, &evidence_text)
                    .map(|decision| (requirement, decision))
            })
            .collect::<perseval_model_runtime::Result<Vec<_>>>()?;
        if decisions
            .iter()
            .any(|(_, decision)| decision.label == TerminalProofLabelV1::Abstain)
        {
            return terminal_proof_abstention(
                evaluator_release.release_id()?,
                projection,
                binding,
                "Perseval found relevant proof, but this run is outside the model’s certified confidence boundary.",
                LearnedAbstentionReasonV1::OutOfDistribution,
            );
        }

        let evidence_record = projection
            .evidence_catalog
            .entries
            .get(&proof_fact.evidence_key)
            .ok_or_else(|| {
                anyhow::anyhow!("terminal proof fact is absent from evidence catalog")
            })?;
        let all_supported = decisions
            .iter()
            .all(|(_, decision)| decision.label == TerminalProofLabelV1::Supported);
        let minimum_support = decisions
            .iter()
            .map(|(_, decision)| f64::from(decision.verdict_probabilities[0]))
            .reduce(f64::min)
            .unwrap_or(0.0);
        let confidence = decisions
            .iter()
            .map(|(_, decision)| f64::from(decision.verdict_confidence))
            .reduce(f64::min)
            .unwrap_or(0.0);
        let criteria = decisions
            .iter()
            .filter_map(|(requirement, decision)| {
                requirement
                    .criterion_id
                    .as_ref()
                    .map(|criterion_id| EvaluationCriterionV1 {
                        criterion_id: criterion_id.clone(),
                        label: terminal_proof_label(decision.label).into(),
                        score: Some(f64::from(decision.verdict_probabilities[0])),
                        passed: decision.label == TerminalProofLabelV1::Supported,
                        evidence_keys: vec![proof_fact.evidence_key.clone()],
                    })
            })
            .collect::<Vec<_>>();
        let evidence = if criteria.is_empty() {
            vec![EvaluationEvidenceCitationV1 {
                evidence_key: proof_fact.evidence_key.clone(),
                evidence_kind: evidence_record.evidence_kind,
                location: evidence_record.location.clone(),
                criterion_id: None,
            }]
        } else {
            criteria
                .iter()
                .map(|criterion| EvaluationEvidenceCitationV1 {
                    evidence_key: proof_fact.evidence_key.clone(),
                    evidence_kind: evidence_record.evidence_kind,
                    location: evidence_record.location.clone(),
                    criterion_id: Some(criterion.criterion_id.clone()),
                })
                .collect()
        };
        let evaluation = LearnedEvaluationV1 {
            schema_version: LEARNED_EVALUATION_SCHEMA_VERSION.into(),
            evaluator_release_id: evaluator_release.release_id()?,
            target_key: projection.target_key.clone(),
            target_revision: projection.target_revision.clone(),
            trace_context_binding_id: binding.binding_id()?,
            projection_hash: projection.projection_hash.clone(),
            verdict: if all_supported {
                LearnedVerdictV1::Pass
            } else {
                LearnedVerdictV1::Fail
            },
            label: Some(
                if all_supported {
                    "complete"
                } else {
                    "incomplete"
                }
                .into(),
            ),
            score: Some(minimum_support),
            model_reported_confidence: Some(confidence),
            explanation: terminal_proof_explanation(all_supported, &decisions, proof_fact),
            evidence,
            criteria,
            abstention_reason: None,
        };
        evaluation.validate_against(&projection.evidence_catalog)?;
        Ok(TaskCompletionExecutionV1 {
            evaluation,
            provider: None,
        })
    }
}

struct TerminalRequirement {
    criterion_id: Option<String>,
    model_text: String,
    display_text: String,
}

fn terminal_requirements(
    projection: &TaskCompletionProjectionV1,
    fallback_goal: &str,
) -> Vec<TerminalRequirement> {
    if projection.criteria.is_empty() {
        return vec![TerminalRequirement {
            criterion_id: None,
            model_text: format!("[deliverable/must] {fallback_goal}"),
            display_text: fallback_goal.into(),
        }];
    }
    projection
        .criteria
        .iter()
        .map(|criterion| {
            let description = criterion
                .description
                .clone()
                .or_else(|| {
                    projection
                        .declared_fields
                        .iter()
                        .find(|field| field.field_id == criterion.field_id)
                        .and_then(|field| field.value.as_ref())
                        .and_then(|value| value.as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| criterion.field_id.clone());
            let importance = match criterion.importance {
                traces_to_evals::SuccessCriterionImportanceV1::Must => "must",
                traces_to_evals::SuccessCriterionImportanceV1::Should => "should",
            };
            TerminalRequirement {
                criterion_id: Some(criterion.criterion_id.clone()),
                model_text: terminal_requirement_model_text(
                    importance,
                    &description,
                    fallback_goal,
                ),
                display_text: description,
            }
        })
        .collect()
}

fn terminal_requirement_model_text(
    importance: &str,
    description: &str,
    active_goal: &str,
) -> String {
    let active_goal = active_goal.trim();
    if active_goal.is_empty()
        || active_goal == "Task intent unavailable from the authorized projection."
    {
        return format!("[deliverable/{importance}] {description}");
    }
    format!(
        "[deliverable/{importance}] The source-native terminal goal predicate is satisfied for \
         the request: {active_goal}\nCriterion: {description}"
    )
}

fn terminal_proof_evidence(facts: &[TaskCompletionTraceFactV1]) -> String {
    let mut facts = facts.iter().collect::<Vec<_>>();
    facts.sort_by_key(|fact| terminal_proof_fact_priority(fact));
    facts
        .into_iter()
        .map(|fact| {
            format!(
                "[{}] {}/{}/{}: {}",
                fact.evidence_id,
                terminal_actor(fact.actor),
                terminal_kind(fact.kind),
                terminal_status(fact.status),
                fact.summary
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn terminal_proof_receipt(fact: &TaskCompletionTraceFactV1) -> bool {
    ["proof_id", "perseval.evidence.proof.id"]
        .iter()
        .any(|key| fact.structured_facts.get(*key).is_some_and(value_present))
}

fn value_present(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::String(value) => !value.trim().is_empty(),
        serde_json::Value::Array(value) => !value.is_empty(),
        serde_json::Value::Object(value) => !value.is_empty(),
        serde_json::Value::Number(_) => true,
    }
}

fn terminal_proof_fact_priority(fact: &TaskCompletionTraceFactV1) -> (u8, std::cmp::Reverse<u32>) {
    (
        if terminal_proof_receipt(fact) {
            0
        } else if fact.mandatory {
            1
        } else {
            2
        },
        std::cmp::Reverse(fact.sequence),
    )
}

fn terminal_actor(actor: TraceFactActorV1) -> &'static str {
    match actor {
        TraceFactActorV1::User => "user",
        TraceFactActorV1::Assistant => "assistant",
        TraceFactActorV1::Tool => "tool",
        TraceFactActorV1::System => "system",
        TraceFactActorV1::ChildAgent => "child_agent",
        TraceFactActorV1::External => "external",
    }
}

fn terminal_kind(kind: TraceFactKindV1) -> &'static str {
    match kind {
        TraceFactKindV1::UserRequest => "user_request",
        TraceFactKindV1::UserClarification => "user_clarification",
        TraceFactKindV1::AssistantMessage => "assistant_message",
        TraceFactKindV1::ToolCall => "tool_call",
        TraceFactKindV1::ToolResult => "tool_result",
        TraceFactKindV1::Error => "error",
        TraceFactKindV1::Verification => "verification",
        TraceFactKindV1::ArtifactMutation => "artifact_mutation",
        TraceFactKindV1::ExternalAction => "external_action",
        TraceFactKindV1::ChildAgentStart => "child_agent_start",
        TraceFactKindV1::ChildAgentResult => "child_agent_result",
        TraceFactKindV1::Cancellation => "cancellation",
    }
}

fn terminal_status(status: TraceFactStatusV1) -> &'static str {
    match status {
        TraceFactStatusV1::Unknown => "unknown",
        TraceFactStatusV1::Running => "running",
        TraceFactStatusV1::Succeeded => "succeeded",
        TraceFactStatusV1::Failed => "failed",
        TraceFactStatusV1::Cancelled => "cancelled",
    }
}

fn terminal_proof_label(label: TerminalProofLabelV1) -> &'static str {
    match label {
        TerminalProofLabelV1::Supported => "supported",
        TerminalProofLabelV1::Contradicted => "contradicted",
        TerminalProofLabelV1::Unknown => "unknown",
        TerminalProofLabelV1::Abstain => "abstain",
    }
}

fn terminal_proof_explanation(
    all_supported: bool,
    decisions: &[(&TerminalRequirement, TerminalProofDecisionV1)],
    proof: &TaskCompletionTraceFactV1,
) -> String {
    if all_supported {
        return format!(
            "The requested outcome is supported by the recorded verifier result: “{}”.",
            bounded_evidence_summary(&proof.summary)
        );
    }
    let unresolved = decisions
        .iter()
        .find(|(_, decision)| decision.label != TerminalProofLabelV1::Supported)
        .map(|(requirement, _)| requirement.display_text.as_str())
        .unwrap_or("the requested outcome");
    format!(
        "Perseval could not verify “{}” from the recorded result: “{}”.",
        bounded_evidence_summary(unresolved),
        bounded_evidence_summary(&proof.summary)
    )
}

fn terminal_proof_abstention(
    evaluator_release_id: String,
    projection: &TaskCompletionProjectionV1,
    binding: &TraceContextBindingV1,
    explanation: &str,
    reason: LearnedAbstentionReasonV1,
) -> anyhow::Result<TaskCompletionExecutionV1> {
    let evaluation = LearnedEvaluationV1 {
        schema_version: LEARNED_EVALUATION_SCHEMA_VERSION.into(),
        evaluator_release_id,
        target_key: projection.target_key.clone(),
        target_revision: projection.target_revision.clone(),
        trace_context_binding_id: binding.binding_id()?,
        projection_hash: projection.projection_hash.clone(),
        verdict: LearnedVerdictV1::Abstain,
        label: None,
        score: None,
        model_reported_confidence: None,
        explanation: explanation.into(),
        evidence: Vec::new(),
        criteria: Vec::new(),
        abstention_reason: Some(reason),
    };
    evaluation.validate_against(&projection.evidence_catalog)?;
    Ok(TaskCompletionExecutionV1 {
        evaluation,
        provider: None,
    })
}

fn local_evidence_priority(
    label: TaskCompletionLabelV1,
    fact: &TaskCompletionTraceFactV1,
) -> (u8, u8, u8, std::cmp::Reverse<u32>) {
    let status = match label {
        TaskCompletionLabelV1::Complete => match fact.status {
            TraceFactStatusV1::Succeeded => 0,
            TraceFactStatusV1::Unknown => 2,
            TraceFactStatusV1::Running => 3,
            TraceFactStatusV1::Failed | TraceFactStatusV1::Cancelled => 4,
        },
        TaskCompletionLabelV1::Incomplete => match fact.status {
            TraceFactStatusV1::Failed | TraceFactStatusV1::Cancelled => 0,
            TraceFactStatusV1::Unknown | TraceFactStatusV1::Running => 1,
            TraceFactStatusV1::Succeeded => 3,
        },
    };
    let kind = match label {
        TaskCompletionLabelV1::Complete => match fact.kind {
            TraceFactKindV1::Verification => 0,
            TraceFactKindV1::ArtifactMutation | TraceFactKindV1::ExternalAction => 1,
            TraceFactKindV1::ToolResult | TraceFactKindV1::ChildAgentResult => 2,
            _ => 3,
        },
        TaskCompletionLabelV1::Incomplete => match fact.kind {
            TraceFactKindV1::Error | TraceFactKindV1::Verification => 0,
            TraceFactKindV1::Cancellation => 1,
            TraceFactKindV1::ToolResult | TraceFactKindV1::ChildAgentResult => 2,
            _ => 3,
        },
    };
    (
        status,
        u8::from(!fact.mandatory),
        kind,
        std::cmp::Reverse(fact.sequence),
    )
}

fn local_decision_explanation(
    label: TaskCompletionLabelV1,
    fact: Option<&TaskCompletionTraceFactV1>,
) -> String {
    let Some(fact) = fact else {
        return match label {
            TaskCompletionLabelV1::Complete => {
                "Perseval found enough trace evidence to support completion.".into()
            }
            TaskCompletionLabelV1::Incomplete => {
                "Perseval could not verify completion from the trace evidence available.".into()
            }
        };
    };
    let summary = local_fact_summary(fact);
    match label {
        TaskCompletionLabelV1::Complete => format!(
            "Perseval marked this task complete. Review this related trace step: “{summary}”."
        ),
        TaskCompletionLabelV1::Incomplete
            if matches!(
                fact.status,
                TraceFactStatusV1::Failed | TraceFactStatusV1::Cancelled
            ) =>
        {
            format!(
                "Perseval marked this task incomplete. This related trace step did not succeed: “{summary}”."
            )
        }
        TaskCompletionLabelV1::Incomplete => format!(
            "Perseval marked this task incomplete. Review this related trace step: “{summary}”."
        ),
    }
}

fn local_fact_summary(fact: &TaskCompletionTraceFactV1) -> String {
    let summary = bounded_evidence_summary(&fact.summary);
    let generic = matches!(
        summary.to_ascii_lowercase().as_str(),
        "success" | "succeeded" | "ok" | "completed" | "done" | "failure" | "failed" | "error"
    );
    if !generic {
        return summary;
    }
    let subject = fact
        .tool_name
        .as_deref()
        .unwrap_or_else(|| local_fact_kind_label(fact.kind));
    format!("{subject} {}", local_fact_status_label(fact.status))
}

fn local_fact_kind_label(kind: TraceFactKindV1) -> &'static str {
    match kind {
        TraceFactKindV1::UserRequest | TraceFactKindV1::UserClarification => "user request",
        TraceFactKindV1::AssistantMessage => "assistant response",
        TraceFactKindV1::ToolCall | TraceFactKindV1::ToolResult => "tool step",
        TraceFactKindV1::Error => "error",
        TraceFactKindV1::Verification => "verification",
        TraceFactKindV1::ArtifactMutation => "artifact change",
        TraceFactKindV1::ExternalAction => "external action",
        TraceFactKindV1::ChildAgentStart | TraceFactKindV1::ChildAgentResult => "child agent",
        TraceFactKindV1::Cancellation => "cancellation",
    }
}

fn local_fact_status_label(status: TraceFactStatusV1) -> &'static str {
    match status {
        TraceFactStatusV1::Unknown => "has no recorded outcome",
        TraceFactStatusV1::Running => "was still running",
        TraceFactStatusV1::Succeeded => "succeeded",
        TraceFactStatusV1::Failed => "failed",
        TraceFactStatusV1::Cancelled => "was cancelled",
    }
}

fn bounded_evidence_summary(summary: &str) -> String {
    const MAX_CHARS: usize = 240;
    let compact = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= MAX_CHARS {
        return compact.trim_end_matches(['.', '!', '?']).to_string();
    }
    let mut bounded = compact.chars().take(MAX_CHARS - 1).collect::<String>();
    if let Some(index) = bounded.rfind(char::is_whitespace) {
        bounded.truncate(index);
    }
    format!("{}…", bounded.trim_end_matches(['.', '!', '?', ',']))
}

pub struct ConfiguredTaskCompletionRunner {
    cloud: OpenAiTaskCompletionRunner,
    local: Option<ConfiguredLocalTaskCompletionRunner>,
}

enum ConfiguredLocalTaskCompletionRunner {
    Structured(Box<LocalOnnxTaskCompletionRunner>),
    TerminalProof(Box<TerminalProofTaskCompletionRunner>),
}

impl ConfiguredLocalTaskCompletionRunner {
    fn load(artifact_dir: &Path) -> anyhow::Result<Self> {
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(artifact_dir.join("manifest.json"))?)?;
        match manifest
            .get("schema_version")
            .and_then(serde_json::Value::as_str)
        {
            Some(perseval_model_runtime::TASK_COMPLETION_MODEL_MANIFEST_SCHEMA_VERSION) => {
                LocalOnnxTaskCompletionRunner::load(artifact_dir)
                    .map(Box::new)
                    .map(Self::Structured)
            }
            Some(perseval_model_runtime::TERMINAL_PROOF_MODEL_MANIFEST_SCHEMA_VERSION) => {
                TerminalProofTaskCompletionRunner::load(artifact_dir)
                    .map(Box::new)
                    .map(Self::TerminalProof)
            }
            _ => anyhow::bail!("unsupported local task-completion model manifest"),
        }
    }

    fn model(&self) -> LocalTaskCompletionModelV1 {
        match self {
            Self::Structured(runner) => runner.model(),
            Self::TerminalProof(runner) => runner.model(),
        }
    }
}

impl TaskCompletionEvaluationRunner for ConfiguredLocalTaskCompletionRunner {
    fn evaluate(
        &self,
        evaluator_release: EvaluatorReleaseSpecV1,
        config: &TaskCompletionReleaseConfigV1,
        projection: &TaskCompletionProjectionV1,
        binding: &TraceContextBindingV1,
    ) -> anyhow::Result<TaskCompletionExecutionV1> {
        match self {
            Self::Structured(runner) => {
                runner.evaluate(evaluator_release, config, projection, binding)
            }
            Self::TerminalProof(runner) => {
                runner.evaluate(evaluator_release, config, projection, binding)
            }
        }
    }
}

impl ConfiguredTaskCompletionRunner {
    pub fn new(local_artifact_dir: Option<&Path>) -> anyhow::Result<Self> {
        Ok(Self {
            cloud: OpenAiTaskCompletionRunner::new()?,
            local: local_artifact_dir
                .map(ConfiguredLocalTaskCompletionRunner::load)
                .transpose()?,
        })
    }

    fn local_model(&self) -> Option<LocalTaskCompletionModelV1> {
        self.local
            .as_ref()
            .map(ConfiguredLocalTaskCompletionRunner::model)
    }
}

impl TaskCompletionEvaluationRunner for ConfiguredTaskCompletionRunner {
    fn evaluate(
        &self,
        evaluator_release: EvaluatorReleaseSpecV1,
        config: &TaskCompletionReleaseConfigV1,
        projection: &TaskCompletionProjectionV1,
        binding: &TraceContextBindingV1,
    ) -> anyhow::Result<TaskCompletionExecutionV1> {
        match &evaluator_release.implementation {
            EvaluationImplementationV1::PromptJudge { .. } => {
                self.cloud
                    .evaluate(evaluator_release, config, projection, binding)
            }
            EvaluationImplementationV1::LocalClassifier { .. } => self
                .local
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no local task-completion artifact is configured"))?
                .evaluate(evaluator_release, config, projection, binding),
            _ => anyhow::bail!("unsupported task-completion evaluator implementation"),
        }
    }
}

/// PV-02's provider-backed task-completion executor. All durable inputs are
/// loaded by exact project-scoped identity before the provider is considered.
pub struct TaskCompletionAssessmentExecutor {
    store: Arc<WorkspaceStore>,
    runner: Arc<dyn TaskCompletionEvaluationRunner>,
}

impl TaskCompletionAssessmentExecutor {
    pub fn openai(store: Arc<WorkspaceStore>) -> std::io::Result<Self> {
        Ok(Self {
            store,
            runner: Arc::new(OpenAiTaskCompletionRunner::new()?),
        })
    }

    pub fn configured(
        store: Arc<WorkspaceStore>,
        local_artifact_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        Self::configured_with_model(store, local_artifact_dir).map(|(executor, _)| executor)
    }

    pub fn configured_with_model(
        store: Arc<WorkspaceStore>,
        local_artifact_dir: Option<&Path>,
    ) -> anyhow::Result<(Self, Option<LocalTaskCompletionModelV1>)> {
        let runner = ConfiguredTaskCompletionRunner::new(local_artifact_dir)?;
        let local_model = runner.local_model();
        Ok((
            Self {
                store,
                runner: Arc::new(runner),
            },
            local_model,
        ))
    }

    pub fn with_runner(
        store: Arc<WorkspaceStore>,
        runner: Arc<dyn TaskCompletionEvaluationRunner>,
    ) -> Self {
        Self { store, runner }
    }
}

impl LearnedAssessmentExecutor for TaskCompletionAssessmentExecutor {
    fn estimated_cost_micros(&self, _claim: Option<&ClaimedAssessmentItemV1>) -> u64 {
        // PV-02 persists the exact preview high estimate on each job item. The
        // store uses that value before this executor is invoked.
        0
    }

    fn execute(&self, claim: &ClaimedAssessmentItemV1) -> AssessmentCommitV1 {
        if let Some(status @ AssessmentItemStatusV1::BudgetBlocked) = claim.preflight_status {
            return non_executable_commit(status, "Project daily assessment budget is exhausted.");
        }
        match self
            .store
            .task_completion_release_config(&claim.project_id, &claim.evaluator_release_id)
        {
            Ok(None) => return FoundationAssessmentExecutor.execute(claim),
            Err(error) => {
                return execution_failure_commit(
                    AssessmentItemStatusV1::Failed,
                    "assessment_configuration_unavailable",
                    &error.to_string(),
                    false,
                    None,
                    None,
                    0,
                    0,
                );
            }
            Ok(Some(_)) => {}
        }
        let inputs = match self.store.assessments().execution_inputs(claim) {
            Ok(inputs) => inputs,
            Err(error) => {
                return execution_failure_commit(
                    AssessmentItemStatusV1::Failed,
                    "assessment_input_unavailable",
                    &error.to_string(),
                    false,
                    None,
                    None,
                    0,
                    0,
                );
            }
        };
        let perseval_store::AssessmentExecutionInputsV1 {
            evaluator,
            config,
            projection,
            binding,
        } = inputs;
        if let Some(status @ AssessmentItemStatusV1::ProviderUnavailable) = claim.preflight_status
            && matches!(
                &evaluator.implementation,
                EvaluationImplementationV1::PromptJudge { .. }
            )
        {
            return abstention_commit_with_catalog(
                claim,
                status,
                LearnedAbstentionReasonV1::ProviderUnavailable,
                "Hosted assessment execution is disabled by the project provider policy.",
                projection.evidence_catalog,
            );
        }

        let started = Instant::now();
        match self
            .runner
            .evaluate(evaluator, &config, &projection, &binding)
        {
            Ok(execution) => task_completion_execution_commit(
                execution,
                projection.evidence_catalog,
                &config,
                started,
            ),
            Err(error) => {
                eprintln!(
                    "task-completion evaluation failed for {} revision {}: {error:#}",
                    claim.logical_trace_id, claim.revision
                );
                task_completion_error_commit(claim, &projection, &config, error, started)
            }
        }
    }
}

pub(crate) struct AssessmentWorker {
    pub(crate) thread: thread::JoinHandle<()>,
}

pub(crate) fn spawn_assessment_worker(
    store: Arc<WorkspaceStore>,
    config: AssessmentConfig,
    executor: Arc<dyn LearnedAssessmentExecutor>,
    shutting_down: Arc<AtomicBool>,
) -> std::io::Result<AssessmentWorker> {
    let thread = thread::Builder::new()
        .name("perseval-learned-assessments".into())
        .spawn(move || {
            if !config.enabled {
                return;
            }
            let lease_owner = format!("assessment-worker-{}", std::process::id());
            while !shutting_down.load(Ordering::Acquire) {
                let estimate = config
                    .estimated_attempt_cost_micros
                    .max(executor.estimated_cost_micros(None));
                match store.assessments().claim_next(&lease_owner, estimate) {
                    Ok(Some(claim)) => {
                        // No SQLite guard exists here. Provider/model work is intentionally
                        // outside the durable writer transaction.
                        let commit = executor.execute(&claim);
                        let _ = store.assessments().commit_attempt(&claim, &commit);
                    }
                    Ok(None) | Err(_) => {
                        thread::sleep(Duration::from_millis(config.poll_interval_ms));
                    }
                }
            }
        })?;
    Ok(AssessmentWorker { thread })
}

fn abstention_commit(
    claim: &ClaimedAssessmentItemV1,
    status: AssessmentItemStatusV1,
    reason: LearnedAbstentionReasonV1,
    explanation: &str,
) -> AssessmentCommitV1 {
    let catalog = EvaluationEvidenceCatalogV1 {
        target_key: claim.logical_trace_id.clone(),
        target_revision: claim.revision.to_string(),
        projection_hash: claim.projection_hash.clone(),
        entries: Default::default(),
    };
    abstention_commit_with_catalog(claim, status, reason, explanation, catalog)
}

fn abstention_commit_with_catalog(
    claim: &ClaimedAssessmentItemV1,
    status: AssessmentItemStatusV1,
    reason: LearnedAbstentionReasonV1,
    explanation: &str,
    catalog: EvaluationEvidenceCatalogV1,
) -> AssessmentCommitV1 {
    let evaluation = LearnedEvaluationV1 {
        schema_version: LEARNED_EVALUATION_SCHEMA_VERSION.into(),
        evaluator_release_id: claim.evaluator_release_id.clone(),
        target_key: claim.logical_trace_id.clone(),
        target_revision: claim.revision.to_string(),
        trace_context_binding_id: claim.context_binding_id.clone(),
        projection_hash: claim.projection_hash.clone(),
        verdict: LearnedVerdictV1::Abstain,
        label: None,
        score: None,
        model_reported_confidence: None,
        explanation: explanation.into(),
        evidence: Vec::new(),
        criteria: Vec::new(),
        abstention_reason: Some(reason),
    };
    AssessmentCommitV1 {
        status,
        evaluation: Some(evaluation),
        evidence_catalog: Some(catalog),
        provider_response: None,
        provider_failure: None,
        charged_cost_micros: 0,
        latency_ms: 0,
        retryable: false,
        error_code: None,
        error_message: None,
    }
}

fn task_completion_execution_commit(
    execution: TaskCompletionExecutionV1,
    evidence_catalog: EvaluationEvidenceCatalogV1,
    config: &TaskCompletionReleaseConfigV1,
    started: Instant,
) -> AssessmentCommitV1 {
    let status = match execution.evaluation.verdict {
        LearnedVerdictV1::Pass | LearnedVerdictV1::Fail => AssessmentItemStatusV1::Succeeded,
        LearnedVerdictV1::Abstain => match execution.evaluation.abstention_reason {
            Some(LearnedAbstentionReasonV1::PrivacyBlocked) => {
                AssessmentItemStatusV1::PrivacyBlocked
            }
            Some(LearnedAbstentionReasonV1::ProviderUnavailable) => {
                AssessmentItemStatusV1::ProviderUnavailable
            }
            Some(LearnedAbstentionReasonV1::NotApplicable) => AssessmentItemStatusV1::NotApplicable,
            _ => AssessmentItemStatusV1::Abstained,
        },
    };
    let charged_cost_micros = execution
        .provider
        .as_ref()
        .map(|response| provider_cost_micros(response, config))
        .unwrap_or(0);
    let latency_ms = execution
        .provider
        .as_ref()
        .map(|response| response.latency_ms)
        .unwrap_or_else(|| elapsed_millis(started));
    AssessmentCommitV1 {
        status,
        evaluation: Some(execution.evaluation),
        evidence_catalog: Some(evidence_catalog),
        provider_response: execution.provider,
        provider_failure: None,
        charged_cost_micros,
        latency_ms,
        retryable: false,
        error_code: None,
        error_message: None,
    }
}

fn task_completion_error_commit(
    claim: &ClaimedAssessmentItemV1,
    projection: &TaskCompletionProjectionV1,
    config: &TaskCompletionReleaseConfigV1,
    error: anyhow::Error,
    started: Instant,
) -> AssessmentCommitV1 {
    if error.downcast_ref::<MissingOpenAiApiKey>().is_some() {
        return abstention_commit_with_catalog(
            claim,
            AssessmentItemStatusV1::ProviderUnavailable,
            LearnedAbstentionReasonV1::ProviderUnavailable,
            "OpenAI provider credentials are not configured for assessment execution.",
            projection.evidence_catalog.clone(),
        );
    }
    if let Some(failure) = error.downcast_ref::<ProviderExecutionFailureV1>() {
        let failure = failure.clone();
        let response = failure.provider_response.clone();
        let failure_message = failure.message.clone();
        let charged_cost_micros = response
            .as_ref()
            .map(|response| provider_cost_micros(response, config))
            .unwrap_or(0);
        let latency_ms = failure.latency_ms.max(elapsed_millis(started));
        return match failure.stage {
            ProviderExecutionStageV1::Transport => execution_failure_commit(
                AssessmentItemStatusV1::ProviderUnavailable,
                "provider_transport_failure",
                &failure_message,
                true,
                Some(projection.evidence_catalog.clone()),
                Some(failure),
                charged_cost_micros,
                latency_ms,
            ),
            ProviderExecutionStageV1::OutputParsing => {
                let mut commit = abstention_commit_with_catalog(
                    claim,
                    AssessmentItemStatusV1::Abstained,
                    LearnedAbstentionReasonV1::InvalidProviderOutput,
                    "The provider response could not be validated as a task-completion judgment.",
                    projection.evidence_catalog.clone(),
                );
                commit.provider_response = response;
                commit.provider_failure = Some(failure);
                commit.charged_cost_micros = charged_cost_micros;
                commit.latency_ms = latency_ms;
                commit.error_code = Some("invalid_provider_output".into());
                commit.error_message = Some(
                    "The provider returned an invalid structured task-completion response.".into(),
                );
                commit
            }
            ProviderExecutionStageV1::ResponseValidation => execution_failure_commit(
                AssessmentItemStatusV1::Failed,
                "provider_response_invalid",
                &failure_message,
                false,
                Some(projection.evidence_catalog.clone()),
                Some(failure),
                charged_cost_micros,
                latency_ms,
            ),
        };
    }
    execution_failure_commit(
        AssessmentItemStatusV1::Failed,
        "task_completion_execution_failed",
        &error.to_string(),
        false,
        Some(projection.evidence_catalog.clone()),
        None,
        0,
        elapsed_millis(started),
    )
}

#[allow(clippy::too_many_arguments)]
fn execution_failure_commit(
    status: AssessmentItemStatusV1,
    error_code: &str,
    message: &str,
    retryable: bool,
    evidence_catalog: Option<EvaluationEvidenceCatalogV1>,
    provider_failure: Option<ProviderExecutionFailureV1>,
    charged_cost_micros: u64,
    latency_ms: u64,
) -> AssessmentCommitV1 {
    let provider_response = provider_failure
        .as_ref()
        .and_then(|failure| failure.provider_response.clone());
    AssessmentCommitV1 {
        status,
        evaluation: None,
        evidence_catalog,
        provider_response,
        provider_failure,
        charged_cost_micros,
        latency_ms,
        retryable,
        error_code: Some(error_code.into()),
        error_message: Some(bounded_error_message(message)),
    }
}

fn provider_cost_micros(
    response: &ProviderResponseEnvelopeV1,
    config: &TaskCompletionReleaseConfigV1,
) -> u64 {
    let Some(usage) = &response.usage else {
        return 0;
    };
    let input_tokens = u64::from(usage.input_tokens.unwrap_or(0));
    let output_tokens = u64::from(usage.output_tokens.unwrap_or(0));
    input_tokens
        .saturating_mul(config.input_cost_micros_per_million_tokens)
        .saturating_add(output_tokens.saturating_mul(config.output_cost_micros_per_million_tokens))
        .saturating_add(999_999)
        / 1_000_000
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn bounded_error_message(message: &str) -> String {
    const MAX_ERROR_CHARS: usize = 2_048;
    let mut bounded = message.chars().take(MAX_ERROR_CHARS).collect::<String>();
    if message.chars().count() > MAX_ERROR_CHARS {
        bounded.push('…');
    }
    bounded
}

fn non_executable_commit(status: AssessmentItemStatusV1, explanation: &str) -> AssessmentCommitV1 {
    AssessmentCommitV1 {
        status,
        evaluation: None,
        evidence_catalog: None,
        provider_response: None,
        provider_failure: None,
        charged_cost_micros: 0,
        latency_ms: 0,
        retryable: false,
        error_code: Some(
            match status {
                AssessmentItemStatusV1::BudgetBlocked => "budget_blocked",
                AssessmentItemStatusV1::PrivacyBlocked => "privacy_blocked",
                _ => "not_executable",
            }
            .into(),
        ),
        error_message: Some(explanation.into()),
    }
}

#[cfg(test)]
mod local_explanation_tests {
    use super::*;
    use std::collections::BTreeMap;
    use traces_to_evals::{TaskCompletionEvidenceLaneV1, TraceFactActorV1, TraceFactKindV1};

    fn fact(
        kind: TraceFactKindV1,
        status: TraceFactStatusV1,
        mandatory: bool,
        sequence: u32,
        summary: &str,
    ) -> TaskCompletionTraceFactV1 {
        TaskCompletionTraceFactV1 {
            evidence_id: format!("E{:04}", sequence + 1),
            evidence_key: format!("evidence-{sequence}"),
            sequence,
            actor: TraceFactActorV1::Tool,
            kind,
            status,
            lane: if mandatory {
                TaskCompletionEvidenceLaneV1::Mandatory
            } else {
                TaskCompletionEvidenceLaneV1::GoalRelevant
            },
            mandatory,
            span_id: Some(format!("span-{sequence}")),
            parent_span_id: None,
            tool_name: Some("test".into()),
            summary: summary.into(),
            structured_facts: BTreeMap::new(),
            token_count: 1,
        }
    }

    #[test]
    fn incomplete_explanation_names_the_failed_trace_step() {
        let failed = fact(
            TraceFactKindV1::Verification,
            TraceFactStatusV1::Failed,
            true,
            4,
            "cargo test failed: one authentication test still fails.",
        );
        let explanation =
            local_decision_explanation(TaskCompletionLabelV1::Incomplete, Some(&failed));
        assert_eq!(
            explanation,
            "Perseval marked this task incomplete. This related trace step did not succeed: “cargo test failed: one authentication test still fails”."
        );
    }

    #[test]
    fn decision_evidence_prefers_outcome_proof_over_assistant_claims() {
        let claim = fact(
            TraceFactKindV1::AssistantMessage,
            TraceFactStatusV1::Succeeded,
            true,
            9,
            "Done.",
        );
        let verification = fact(
            TraceFactKindV1::Verification,
            TraceFactStatusV1::Succeeded,
            true,
            8,
            "All 284 tests passed.",
        );
        assert!(
            local_evidence_priority(TaskCompletionLabelV1::Complete, &verification)
                < local_evidence_priority(TaskCompletionLabelV1::Complete, &claim)
        );
    }

    #[test]
    fn evidence_summary_is_bounded_at_a_word_boundary() {
        let summary = "repeated evidence ".repeat(30);
        let bounded = bounded_evidence_summary(&summary);
        assert!(bounded.ends_with('…'));
        assert!(bounded.chars().count() <= 240);
    }

    #[test]
    fn generic_evidence_summary_names_the_concrete_tool_outcome() {
        let succeeded = fact(
            TraceFactKindV1::Verification,
            TraceFactStatusV1::Succeeded,
            true,
            2,
            "success",
        );
        assert_eq!(local_fact_summary(&succeeded), "test succeeded");
    }

    #[test]
    fn terminal_proof_receipt_is_rendered_before_other_mandatory_facts() {
        let mut proof = fact(
            TraceFactKindV1::Verification,
            TraceFactStatusV1::Succeeded,
            false,
            2,
            "The checkout total is $42.00.",
        );
        proof
            .structured_facts
            .insert("perseval.evidence.proof.id".into(), "receipt-42".into());
        let later_mandatory = fact(
            TraceFactKindV1::AssistantMessage,
            TraceFactStatusV1::Succeeded,
            true,
            9,
            "Done.",
        );

        assert!(terminal_proof_receipt(&proof));
        assert!(
            terminal_proof_evidence(&[later_mandatory, proof])
                .starts_with("[E0003] tool/verification/succeeded")
        );
    }

    #[test]
    fn terminal_proof_explanation_names_the_unverified_requirement() {
        let proof = fact(
            TraceFactKindV1::Verification,
            TraceFactStatusV1::Failed,
            true,
            3,
            "The confirmation page was not visible.",
        );
        let requirement = TerminalRequirement {
            criterion_id: Some("criterion-1".into()),
            model_text: "[deliverable/must] submit the order".into(),
            display_text: "submit the order".into(),
        };
        let decision = TerminalProofDecisionV1 {
            model_id: "model".into(),
            label: TerminalProofLabelV1::Contradicted,
            accepted: true,
            verdict_confidence: 0.95,
            proof_certainty: 0.96,
            prototype_distance: 0.1,
            verdict_probabilities: vec![0.01, 0.95, 0.04],
            proof_probabilities: vec![0.04, 0.96],
            calibration_version: "calibration".into(),
        };

        assert_eq!(
            terminal_proof_explanation(false, &[(&requirement, decision)], &proof),
            "Perseval could not verify “submit the order” from the recorded result: “The confirmation page was not visible”."
        );
    }

    #[test]
    fn terminal_requirement_keeps_the_active_goal_with_the_atomic_criterion() {
        assert_eq!(
            terminal_requirement_model_text(
                "must",
                "Support the outcome with trace evidence.",
                "Submit the checkout order.",
            ),
            "[deliverable/must] The source-native terminal goal predicate is satisfied for the \
             request: Submit the checkout order.\nCriterion: Support the outcome with trace \
             evidence."
        );
    }
}
