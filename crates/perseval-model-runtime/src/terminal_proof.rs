use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ort::session::{Session, SessionInputValue};
use serde::{Deserialize, Serialize};
use tokenizers::{Tokenizer, TruncationDirection, TruncationParams, TruncationStrategy};
use traceeval_contracts::{EvaluationImplementationV1, EvaluatorReleaseSpecV1, LearnedTaskKind};

use crate::{
    ArtifactFileV1, ExpectedTensorV1, Result, TensorElementTypeV1, TensorFixtureV1, TensorSpecV1,
    element_count, invalid, require_non_empty, require_sha256, resolved_artifact_path,
    tensor_input, validate_inputs, validate_shape, validate_tensor_session_contract,
    validate_tensor_specs, verified_file,
};

pub const TERMINAL_PROOF_MODEL_MANIFEST_SCHEMA_VERSION: &str =
    "perseval.terminal_proof_model_manifest.v1";
pub const TERMINAL_PROOF_CALIBRATION_SCHEMA_VERSION: &str =
    "perseval.terminal_proof_calibration.v1";
pub const TERMINAL_PROOF_PARITY_FIXTURE_SCHEMA_VERSION: &str =
    "perseval.terminal_proof_onnx_parity.v1";
pub const TERMINAL_PROOF_ONNX_RUNTIME_VERSION: &str = "perseval.terminal_proof_onnx.v1";
pub const TERMINAL_PROOF_INPUT_SCHEMA_VERSION: &str = "perseval.terminal_proof_text_pair.v1";

const INPUT_IDS: &str = "input_ids";
const ATTENTION_MASK: &str = "attention_mask";
const VERDICT_LOGITS: &str = "verdict_logits";
const PROOF_LOGITS: &str = "proof_logits";
const PROTOTYPE_DISTANCE: &str = "prototype_distance";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalProofLineageV1 {
    pub base_model_id: String,
    pub base_model_revision: String,
    pub checkpoint_sha256: String,
    pub development_records_sha256: String,
    pub development_records: usize,
    pub training_version: String,
    pub training_seed: u64,
    pub calibration_version: String,
    pub certification_report_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofModelManifestV1 {
    pub schema_version: String,
    pub model_id: String,
    pub runtime_version: String,
    pub model_file: ArtifactFileV1,
    pub tokenizer_file: ArtifactFileV1,
    pub calibration_file: ArtifactFileV1,
    pub parity_file: ArtifactFileV1,
    pub parity_absolute_tolerance: f32,
    pub maximum_length: usize,
    pub inputs: Vec<TensorSpecV1>,
    pub outputs: Vec<TensorSpecV1>,
    pub input_schema_version: String,
    pub lineage: TerminalProofLineageV1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofPolicyV1 {
    pub name: String,
    pub verdict_confidence_threshold: f32,
    pub proof_certainty_threshold: f32,
    pub prototype_distance_threshold: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofCertificationV1 {
    pub report_sha256: String,
    pub scope: String,
    pub sources: BTreeMap<String, usize>,
    pub records: usize,
    pub unseen_source_certified: bool,
    pub frozen_comparison_opened: bool,
    pub target_group_risk: f32,
    pub delta: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofCalibrationV1 {
    pub schema_version: String,
    pub version: String,
    pub selected_policy: TerminalProofPolicyV1,
    pub verdict_labels: Vec<String>,
    pub proof_labels: Vec<String>,
    pub decision: BTreeMap<String, String>,
    pub certification: TerminalProofCertificationV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProofLabelV1 {
    Supported,
    Contradicted,
    Unknown,
    Abstain,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofDecisionV1 {
    pub model_id: String,
    pub label: TerminalProofLabelV1,
    pub accepted: bool,
    pub verdict_confidence: f32,
    pub proof_certainty: f32,
    pub prototype_distance: f32,
    pub verdict_probabilities: Vec<f32>,
    pub proof_probabilities: Vec<f32>,
    pub calibration_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofParityCaseV1 {
    pub case_id: String,
    pub requirement: String,
    pub evidence: String,
    pub inputs: Vec<TensorFixtureV1>,
    pub expected_outputs: Vec<ExpectedTensorV1>,
    pub expected_decision: TerminalProofExpectedDecisionV1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofExpectedDecisionV1 {
    pub accepted: bool,
    pub verdict: String,
    pub verdict_confidence: f32,
    pub proof_certainty: f32,
    pub prototype_distance: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalProofParityFixtureV1 {
    pub schema_version: String,
    pub model_id: String,
    pub absolute_tolerance: f32,
    pub maximum_python_onnx_error: f32,
    pub cases: Vec<TerminalProofParityCaseV1>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TerminalProofParityReportV1 {
    pub model_id: String,
    pub cases: usize,
    pub compared_values: usize,
    pub maximum_absolute_error: f32,
    pub maximum_tokenizer_difference: usize,
    pub decision_mismatches: usize,
    pub absolute_tolerance: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TerminalProofArtifactVerificationV1 {
    pub model_id: String,
    pub model_path: PathBuf,
    pub tokenizer_path: PathBuf,
    pub calibration_path: PathBuf,
    pub parity_path: PathBuf,
    pub verified_files: usize,
}

pub struct TerminalProofOnnxRuntime {
    manifest: TerminalProofModelManifestV1,
    calibration: TerminalProofCalibrationV1,
    session: Session,
    tokenizer: Tokenizer,
}

impl TerminalProofOnnxRuntime {
    pub fn load(artifact_dir: &Path) -> Result<Self> {
        let (manifest, calibration, report) = verify_terminal_proof_artifact(artifact_dir)?;
        let session = Session::builder()?.commit_from_file(report.model_path)?;
        validate_tensor_session_contract(&session, &manifest.inputs, &manifest.outputs)?;
        let mut tokenizer = Tokenizer::from_file(report.tokenizer_path)
            .map_err(|error| invalid(format!("terminal-proof tokenizer is invalid: {error}")))?;
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: manifest.maximum_length,
                strategy: TruncationStrategy::LongestFirst,
                stride: 0,
                direction: TruncationDirection::Right,
            }))
            .map_err(|error| {
                invalid(format!(
                    "terminal-proof tokenizer truncation could not be configured: {error}"
                ))
            })?;
        Ok(Self {
            manifest,
            calibration,
            session,
            tokenizer,
        })
    }

    pub fn manifest(&self) -> &TerminalProofModelManifestV1 {
        &self.manifest
    }

    pub fn calibration(&self) -> &TerminalProofCalibrationV1 {
        &self.calibration
    }

    pub fn bind_to_release(&self, release: &EvaluatorReleaseSpecV1) -> Result<()> {
        release
            .validate()
            .map_err(|error| invalid(format!("evaluator release is invalid: {error}")))?;
        if release.task_kind != LearnedTaskKind::TaskCompletion {
            return Err(invalid("terminal-proof artifact requires task completion"));
        }
        let EvaluationImplementationV1::LocalClassifier {
            model_artifact_id,
            tokenizer_artifact_id,
            feature_schema_id,
            runtime_version,
        } = &release.implementation
        else {
            return Err(invalid("evaluator release is not a local classifier"));
        };
        for (actual, expected, field) in [
            (
                model_artifact_id.as_str(),
                self.manifest.model_file.sha256.as_str(),
                "model artifact",
            ),
            (
                tokenizer_artifact_id.as_str(),
                self.manifest.tokenizer_file.sha256.as_str(),
                "tokenizer artifact",
            ),
            (
                feature_schema_id.as_str(),
                self.manifest.input_schema_version.as_str(),
                "input schema",
            ),
            (
                runtime_version.as_str(),
                self.manifest.runtime_version.as_str(),
                "runtime version",
            ),
        ] {
            if actual != expected {
                return Err(invalid(format!(
                    "evaluator {field} does not match the verified terminal-proof artifact: \
                     expected {expected}, got {actual}"
                )));
            }
        }
        Ok(())
    }

    pub fn count_tokens(&self, text: &str) -> Result<u32> {
        let encoding = self
            .tokenizer
            .encode(text, false)
            .map_err(|error| invalid(format!("tokenization failed: {error}")))?;
        u32::try_from(encoding.len()).map_err(|_| invalid("token count exceeds u32"))
    }

    pub fn encode_pair(&self, requirement: &str, evidence: &str) -> Result<Vec<TensorFixtureV1>> {
        require_non_empty(requirement, "terminal-proof requirement")?;
        require_non_empty(evidence, "terminal-proof evidence")?;
        let encoding = self
            .tokenizer
            .encode((requirement, evidence), true)
            .map_err(|error| invalid(format!("pair tokenization failed: {error}")))?;
        let ids = encoding
            .get_ids()
            .iter()
            .map(|value| i64::from(*value))
            .collect::<Vec<_>>();
        let mask = encoding
            .get_attention_mask()
            .iter()
            .map(|value| i64::from(*value))
            .collect::<Vec<_>>();
        let shape = vec![1, ids.len()];
        let inputs = vec![
            TensorFixtureV1 {
                name: INPUT_IDS.into(),
                element_type: TensorElementTypeV1::I64,
                shape: shape.clone(),
                f32_values: Vec::new(),
                i64_values: ids,
            },
            TensorFixtureV1 {
                name: ATTENTION_MASK.into(),
                element_type: TensorElementTypeV1::I64,
                shape,
                f32_values: Vec::new(),
                i64_values: mask,
            },
        ];
        validate_inputs(&inputs, &self.manifest.inputs)?;
        Ok(inputs)
    }

    pub fn infer(&mut self, inputs: &[TensorFixtureV1]) -> Result<Vec<ExpectedTensorV1>> {
        validate_inputs(inputs, &self.manifest.inputs)?;
        let session_inputs = inputs
            .iter()
            .map(tensor_input)
            .collect::<Result<Vec<(Cow<'static, str>, SessionInputValue<'static>)>>>()?;
        let outputs = self.session.run(session_inputs)?;
        self.manifest
            .outputs
            .iter()
            .map(|spec| {
                let value = outputs
                    .get(&spec.name)
                    .ok_or_else(|| invalid(format!("model omitted output {}", spec.name)))?;
                let (shape, values) = value.try_extract_tensor::<f32>()?;
                let shape = shape
                    .iter()
                    .map(|dimension| {
                        usize::try_from(*dimension).map_err(|_| {
                            invalid(format!("output {} has a negative dimension", spec.name))
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                validate_shape(&shape, &spec.dimensions, &spec.name)?;
                if values.len() != element_count(&shape)?
                    || !values.iter().all(|value| value.is_finite())
                {
                    return Err(invalid(format!(
                        "model output {} contains invalid values",
                        spec.name
                    )));
                }
                Ok(ExpectedTensorV1 {
                    name: spec.name.clone(),
                    shape,
                    f32_values: values.to_vec(),
                })
            })
            .collect()
    }

    pub fn decide_text_pair(
        &mut self,
        requirement: &str,
        evidence: &str,
    ) -> Result<TerminalProofDecisionV1> {
        let inputs = self.encode_pair(requirement, evidence)?;
        let outputs = self.infer(&inputs)?;
        decision_from_outputs(&self.manifest, &self.calibration, &outputs)
    }

    pub fn run_parity(
        &mut self,
        fixture: &TerminalProofParityFixtureV1,
    ) -> Result<TerminalProofParityReportV1> {
        validate_parity_fixture(fixture, &self.manifest)?;
        let mut compared_values = 0;
        let mut maximum_absolute_error = 0.0_f32;
        let mut maximum_tokenizer_difference = 0;
        let mut decision_mismatches = 0;
        for case in &fixture.cases {
            let encoded = self.encode_pair(&case.requirement, &case.evidence)?;
            maximum_tokenizer_difference = maximum_tokenizer_difference.max(
                encoded
                    .iter()
                    .zip(&case.inputs)
                    .map(|(actual, expected)| {
                        usize::from(
                            actual.name != expected.name
                                || actual.shape != expected.shape
                                || actual.i64_values != expected.i64_values,
                        )
                    })
                    .sum(),
            );
            let outputs = self.infer(&encoded)?;
            for expected in &case.expected_outputs {
                let actual = outputs
                    .iter()
                    .find(|output| output.name == expected.name)
                    .ok_or_else(|| invalid(format!("missing parity output {}", expected.name)))?;
                if actual.shape != expected.shape {
                    return Err(invalid(format!(
                        "parity case {} output {} shape differs",
                        case.case_id, expected.name
                    )));
                }
                for (actual, expected) in actual.f32_values.iter().zip(&expected.f32_values) {
                    maximum_absolute_error = maximum_absolute_error.max((actual - expected).abs());
                    compared_values += 1;
                }
            }
            let decision = decision_from_outputs(&self.manifest, &self.calibration, &outputs)?;
            if decision.accepted != case.expected_decision.accepted
                || terminal_label_name(decision.label) != case.expected_decision.verdict
            {
                decision_mismatches += 1;
            }
        }
        if maximum_tokenizer_difference != 0 {
            return Err(invalid("Rust and Python tokenizer outputs differ"));
        }
        if maximum_absolute_error > fixture.absolute_tolerance {
            return Err(invalid(format!(
                "maximum parity error {maximum_absolute_error} exceeds {}",
                fixture.absolute_tolerance
            )));
        }
        if decision_mismatches != 0 {
            return Err(invalid("Rust and Python selective decisions differ"));
        }
        Ok(TerminalProofParityReportV1 {
            model_id: fixture.model_id.clone(),
            cases: fixture.cases.len(),
            compared_values,
            maximum_absolute_error,
            maximum_tokenizer_difference,
            decision_mismatches,
            absolute_tolerance: fixture.absolute_tolerance,
        })
    }
}

pub fn load_terminal_proof_manifest(artifact_dir: &Path) -> Result<TerminalProofModelManifestV1> {
    let path = resolved_artifact_path(artifact_dir, Path::new("manifest.json"))?;
    let manifest: TerminalProofModelManifestV1 = serde_json::from_slice(&fs::read(path)?)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

pub fn load_terminal_proof_parity_fixture(
    artifact_dir: &Path,
    manifest: &TerminalProofModelManifestV1,
) -> Result<TerminalProofParityFixtureV1> {
    let path = verified_file(artifact_dir, &manifest.parity_file)?;
    let fixture = serde_json::from_slice(&fs::read(path)?)?;
    validate_parity_fixture(&fixture, manifest)?;
    Ok(fixture)
}

pub fn verify_terminal_proof_artifact(
    artifact_dir: &Path,
) -> Result<(
    TerminalProofModelManifestV1,
    TerminalProofCalibrationV1,
    TerminalProofArtifactVerificationV1,
)> {
    if !artifact_dir.is_dir() {
        return Err(invalid("artifact directory does not exist"));
    }
    let manifest = load_terminal_proof_manifest(artifact_dir)?;
    let model_path = verified_file(artifact_dir, &manifest.model_file)?;
    let tokenizer_path = verified_file(artifact_dir, &manifest.tokenizer_file)?;
    let calibration_path = verified_file(artifact_dir, &manifest.calibration_file)?;
    let parity_path = verified_file(artifact_dir, &manifest.parity_file)?;
    let calibration: TerminalProofCalibrationV1 =
        serde_json::from_slice(&fs::read(&calibration_path)?)?;
    validate_calibration(&calibration, &manifest)?;
    let report = TerminalProofArtifactVerificationV1 {
        model_id: manifest.model_id.clone(),
        model_path,
        tokenizer_path,
        calibration_path,
        parity_path,
        verified_files: 4,
    };
    Ok((manifest, calibration, report))
}

fn validate_manifest(manifest: &TerminalProofModelManifestV1) -> Result<()> {
    if manifest.schema_version != TERMINAL_PROOF_MODEL_MANIFEST_SCHEMA_VERSION {
        return Err(invalid("unsupported terminal-proof model manifest schema"));
    }
    require_non_empty(&manifest.model_id, "model_id")?;
    if manifest.runtime_version != TERMINAL_PROOF_ONNX_RUNTIME_VERSION {
        return Err(invalid("unsupported terminal-proof runtime version"));
    }
    if manifest.input_schema_version != TERMINAL_PROOF_INPUT_SCHEMA_VERSION {
        return Err(invalid("unsupported terminal-proof input schema"));
    }
    if manifest.maximum_length == 0 {
        return Err(invalid("terminal-proof maximum length must be positive"));
    }
    for file in [
        &manifest.model_file,
        &manifest.tokenizer_file,
        &manifest.calibration_file,
        &manifest.parity_file,
    ] {
        crate::validate_file_record(file)?;
    }
    let distinct = [
        &manifest.model_file.path,
        &manifest.tokenizer_file.path,
        &manifest.calibration_file.path,
        &manifest.parity_file.path,
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    if distinct.len() != 4 {
        return Err(invalid("terminal-proof artifact files must be distinct"));
    }
    validate_tensor_specs(&manifest.inputs, "input")?;
    validate_tensor_specs(&manifest.outputs, "output")?;
    let expected_inputs = BTreeSet::from([INPUT_IDS, ATTENTION_MASK]);
    let actual_inputs = manifest
        .inputs
        .iter()
        .map(|spec| spec.name.as_str())
        .collect::<BTreeSet<_>>();
    if actual_inputs != expected_inputs
        || manifest
            .inputs
            .iter()
            .any(|spec| spec.element_type != TensorElementTypeV1::I64)
    {
        return Err(invalid(
            "terminal-proof inputs must be input_ids and attention_mask i64",
        ));
    }
    let expected_outputs = BTreeSet::from([VERDICT_LOGITS, PROOF_LOGITS, PROTOTYPE_DISTANCE]);
    let actual_outputs = manifest
        .outputs
        .iter()
        .map(|spec| spec.name.as_str())
        .collect::<BTreeSet<_>>();
    if actual_outputs != expected_outputs
        || manifest
            .outputs
            .iter()
            .any(|spec| spec.element_type != TensorElementTypeV1::F32)
    {
        return Err(invalid("terminal-proof output contract differs"));
    }
    if !manifest.parity_absolute_tolerance.is_finite()
        || !(0.0..=0.01).contains(&manifest.parity_absolute_tolerance)
        || manifest.parity_absolute_tolerance == 0.0
    {
        return Err(invalid("terminal-proof parity tolerance is invalid"));
    }
    for (value, field) in [
        (&manifest.lineage.base_model_id, "base model"),
        (&manifest.lineage.base_model_revision, "base revision"),
        (&manifest.lineage.training_version, "training version"),
        (&manifest.lineage.calibration_version, "calibration version"),
    ] {
        require_non_empty(value, field)?;
    }
    for (value, field) in [
        (&manifest.lineage.checkpoint_sha256, "checkpoint hash"),
        (
            &manifest.lineage.development_records_sha256,
            "development records hash",
        ),
        (
            &manifest.lineage.certification_report_sha256,
            "certification report hash",
        ),
    ] {
        require_sha256(value, field)?;
    }
    Ok(())
}

fn validate_calibration(
    calibration: &TerminalProofCalibrationV1,
    manifest: &TerminalProofModelManifestV1,
) -> Result<()> {
    if calibration.schema_version != TERMINAL_PROOF_CALIBRATION_SCHEMA_VERSION {
        return Err(invalid("unsupported terminal-proof calibration schema"));
    }
    if calibration.version != manifest.lineage.calibration_version {
        return Err(invalid(
            "terminal-proof calibration version differs from lineage",
        ));
    }
    if calibration.verdict_labels != ["supported", "contradicted", "unknown"]
        || calibration.proof_labels != ["absent", "present"]
    {
        return Err(invalid("terminal-proof label order differs"));
    }
    let policy = &calibration.selected_policy;
    require_non_empty(&policy.name, "terminal-proof policy")?;
    for (value, field) in [
        (policy.verdict_confidence_threshold, "verdict confidence"),
        (policy.proof_certainty_threshold, "proof certainty"),
        (policy.prototype_distance_threshold, "prototype distance"),
    ] {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(invalid(format!("{field} threshold must be within [0, 1]")));
        }
    }
    if calibration.certification.unseen_source_certified
        || calibration.certification.frozen_comparison_opened
    {
        return Err(invalid(
            "terminal-proof artifact overstates its certification scope",
        ));
    }
    require_sha256(
        &calibration.certification.report_sha256,
        "certification report hash",
    )?;
    require_non_empty(&calibration.certification.scope, "certification scope")?;
    Ok(())
}

fn validate_parity_fixture(
    fixture: &TerminalProofParityFixtureV1,
    manifest: &TerminalProofModelManifestV1,
) -> Result<()> {
    if fixture.schema_version != TERMINAL_PROOF_PARITY_FIXTURE_SCHEMA_VERSION
        || fixture.model_id != manifest.model_id
        || fixture.absolute_tolerance != manifest.parity_absolute_tolerance
        || fixture.cases.is_empty()
    {
        return Err(invalid("terminal-proof parity fixture identity differs"));
    }
    let mut ids = BTreeSet::new();
    for case in &fixture.cases {
        require_non_empty(&case.case_id, "parity case")?;
        require_non_empty(&case.requirement, "parity requirement")?;
        require_non_empty(&case.evidence, "parity evidence")?;
        if !ids.insert(&case.case_id) {
            return Err(invalid("duplicate terminal-proof parity case"));
        }
        validate_inputs(&case.inputs, &manifest.inputs)?;
        if case.expected_outputs.len() != manifest.outputs.len() {
            return Err(invalid("terminal-proof parity output count differs"));
        }
        for spec in &manifest.outputs {
            let output = case
                .expected_outputs
                .iter()
                .find(|output| output.name == spec.name)
                .ok_or_else(|| invalid(format!("parity output {} is missing", spec.name)))?;
            validate_shape(&output.shape, &spec.dimensions, &spec.name)?;
            if output.f32_values.len() != element_count(&output.shape)? {
                return Err(invalid("terminal-proof parity output length differs"));
            }
        }
    }
    Ok(())
}

fn decision_from_outputs(
    manifest: &TerminalProofModelManifestV1,
    calibration: &TerminalProofCalibrationV1,
    outputs: &[ExpectedTensorV1],
) -> Result<TerminalProofDecisionV1> {
    let verdict_logits = output_values(outputs, VERDICT_LOGITS, 3)?;
    let proof_logits = output_values(outputs, PROOF_LOGITS, 2)?;
    let distance = *output_values(outputs, PROTOTYPE_DISTANCE, 1)?
        .first()
        .ok_or_else(|| invalid("prototype distance is missing"))?;
    let verdict_probabilities = softmax(verdict_logits)?;
    let proof_probabilities = softmax(proof_logits)?;
    let (verdict_index, verdict_confidence) = maximum(&verdict_probabilities)?;
    let (_, proof_certainty) = maximum(&proof_probabilities)?;
    let policy = &calibration.selected_policy;
    let accepted = verdict_confidence >= policy.verdict_confidence_threshold
        && proof_certainty >= policy.proof_certainty_threshold
        && distance <= policy.prototype_distance_threshold;
    let label = if !accepted {
        TerminalProofLabelV1::Abstain
    } else {
        match verdict_index {
            0 => TerminalProofLabelV1::Supported,
            1 => TerminalProofLabelV1::Contradicted,
            2 => TerminalProofLabelV1::Unknown,
            _ => {
                return Err(invalid(
                    "terminal-proof verdict index is outside its labels",
                ));
            }
        }
    };
    Ok(TerminalProofDecisionV1 {
        model_id: manifest.model_id.clone(),
        label,
        accepted,
        verdict_confidence,
        proof_certainty,
        prototype_distance: distance,
        verdict_probabilities,
        proof_probabilities,
        calibration_version: calibration.version.clone(),
    })
}

fn output_values<'a>(
    outputs: &'a [ExpectedTensorV1],
    name: &str,
    expected: usize,
) -> Result<&'a [f32]> {
    let output = outputs
        .iter()
        .find(|output| output.name == name)
        .ok_or_else(|| invalid(format!("terminal-proof output {name} is missing")))?;
    if output.shape.first() != Some(&1) || output.f32_values.len() != expected {
        return Err(invalid(format!(
            "terminal-proof output {name} has an invalid single-item shape"
        )));
    }
    Ok(&output.f32_values)
}

fn softmax(logits: &[f32]) -> Result<Vec<f32>> {
    let maximum = logits
        .iter()
        .copied()
        .reduce(f32::max)
        .ok_or_else(|| invalid("cannot normalize empty logits"))?;
    let exponentials = logits
        .iter()
        .map(|value| (*value - maximum).exp())
        .collect::<Vec<_>>();
    let denominator = exponentials.iter().sum::<f32>();
    if !denominator.is_finite() || denominator <= 0.0 {
        return Err(invalid("terminal-proof logits cannot be normalized"));
    }
    Ok(exponentials
        .into_iter()
        .map(|value| value / denominator)
        .collect())
}

fn maximum(values: &[f32]) -> Result<(usize, f32)> {
    values
        .iter()
        .copied()
        .enumerate()
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .ok_or_else(|| invalid("cannot select from empty probabilities"))
}

fn terminal_label_name(label: TerminalProofLabelV1) -> &'static str {
    match label {
        TerminalProofLabelV1::Supported => "supported",
        TerminalProofLabelV1::Contradicted => "contradicted",
        TerminalProofLabelV1::Unknown => "unknown",
        TerminalProofLabelV1::Abstain => "abstain",
    }
}
