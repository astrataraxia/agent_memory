use crate::config::Config;
use crate::domain::CurationKind;
use crate::storage::Storage;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutoCurateReport {
    pub classified: usize,
    pub elapsed_ms: u128,
    pub counts: BTreeMap<CurationKind, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurationPrediction {
    pub kind: CurationKind,
    pub confidence: f32,
    pub worth_saving_prob: f32,
    pub worth_saving: bool,
    pub probs: BTreeMap<CurationKind, f32>,
}

pub fn default_curation_model_dir() -> PathBuf {
    if let Some(data_dir) = dirs::data_local_dir() {
        data_dir
            .join("agent-memory")
            .join("models")
            .join("curation")
    } else if let Some(home) = dirs::home_dir() {
        home.join(".agent-memory").join("models").join("curation")
    } else {
        PathBuf::from("models").join("curation")
    }
}

pub fn resolve_curation_model_dir(cfg: &Config) -> PathBuf {
    cfg.curation_model_dir
        .clone()
        .unwrap_or_else(default_curation_model_dir)
}

pub fn is_model_available(model_dir: &Path) -> bool {
    model_dir.join("model_int8.onnx").exists() && model_dir.join("tokenizer.json").exists()
}

pub fn is_auto_curate_ready(cfg: &Config) -> bool {
    #[cfg(feature = "decision")]
    {
        cfg.auto_curate
            && cfg.auto_curate_limit > 0
            && is_model_available(&resolve_curation_model_dir(cfg))
    }
    #[cfg(not(feature = "decision"))]
    {
        let _ = cfg;
        false
    }
}

/// Best-effort automatic curation of unclassified conversation messages (`event_type = 'message'`).
/// Silent no-op when `decision` feature is disabled, `cfg.auto_curate` is false, the local ONNX
/// model is not installed, or there are no unclassified messages (avoiding model load overhead).
pub fn curate_pending_best_effort(
    storage: &Storage,
    cfg: &Config,
    max_events: usize,
    time_budget: Option<Duration>,
) -> Result<AutoCurateReport> {
    #[cfg(not(feature = "decision"))]
    {
        let _ = (storage, cfg, max_events, time_budget);
        Ok(AutoCurateReport::default())
    }

    #[cfg(feature = "decision")]
    {
        if !cfg.auto_curate || max_events == 0 {
            return Ok(AutoCurateReport::default());
        }
        let dir = resolve_curation_model_dir(cfg);
        if !is_model_available(&dir) {
            return Ok(AutoCurateReport::default());
        }

        // Check for unclassified messages BEFORE loading the ~295 MB ONNX model.
        let pending = storage.list_uncurated_events(max_events, true)?;
        if pending.is_empty() {
            return Ok(AutoCurateReport::default());
        }

        let t0 = std::time::Instant::now();
        let mut clf = CurationClassifier::load(&dir)?;
        let model_name = clf.model_name().to_string();
        let mut counts = BTreeMap::new();
        let mut classified = 0usize;

        for (ev_id, role, ev_type, content) in &pending {
            if let Some(budget) = time_budget {
                if classified > 0 && t0.elapsed() >= budget {
                    break;
                }
            }
            let input = format!("[{}/{}] {}", role, ev_type, content.trim());
            let pred = clf.classify(&input)?;
            *counts.entry(pred.kind).or_insert(0) += 1;
            storage.upsert_event_curation(*ev_id, &pred, &model_name)?;
            classified += 1;
        }

        Ok(AutoCurateReport {
            classified,
            elapsed_ms: t0.elapsed().as_millis(),
            counts,
        })
    }
}

pub fn softmax(logits: &[f32]) -> Vec<f32> {
    if logits.is_empty() {
        return Vec::new();
    }
    let max_val = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = logits.iter().map(|&x| (x - max_val).exp()).collect();
    let sum: f32 = exps.iter().sum();
    if sum <= 0.0 || !sum.is_finite() {
        return vec![1.0 / logits.len() as f32; logits.len()];
    }
    exps.into_iter().map(|e| e / sum).collect()
}

pub fn prediction_from_logits(classes: &[CurationKind], logits: &[f32]) -> CurationPrediction {
    let probs_vec = softmax(logits);
    let mut probs = BTreeMap::new();
    let mut best_idx = 0usize;
    let mut best_prob = -1.0f32;
    let mut noise_prob = 0.0f32;

    for (i, &cls) in classes.iter().enumerate() {
        let p = probs_vec.get(i).copied().unwrap_or(0.0);
        probs.insert(cls, p);
        if p > best_prob {
            best_prob = p;
            best_idx = i;
        }
        if cls == CurationKind::Noise {
            noise_prob = p;
        }
    }

    let kind = classes
        .get(best_idx)
        .copied()
        .unwrap_or(CurationKind::Noise);
    let worth_saving_prob = (1.0 - noise_prob).clamp(0.0, 1.0);
    CurationPrediction {
        kind,
        confidence: best_prob.clamp(0.0, 1.0),
        worth_saving_prob,
        worth_saving: worth_saving_prob >= 0.5,
        probs,
    }
}

#[cfg(feature = "decision")]
mod onnx_impl {
    use super::*;
    use anyhow::{anyhow, Context};
    use ort::session::Session;
    use ort::value::Tensor;
    use tokenizers::{Tokenizer, TruncationParams};

    const MAX_SEQ_LEN: usize = 256;

    #[derive(Deserialize)]
    struct LabelsFile {
        classes: Vec<CurationKind>,
    }

    pub struct CurationClassifier {
        session: Session,
        tokenizer: Tokenizer,
        classes: Vec<CurationKind>,
        model_name: String,
    }

    impl CurationClassifier {
        pub fn load(model_dir: &Path) -> Result<Self> {
            let model_path = model_dir.join("model_int8.onnx");
            let tokenizer_path = model_dir.join("tokenizer.json");
            let labels_path = model_dir.join("labels.json");

            if !model_path.exists() {
                return Err(anyhow!("ONNX model not found at {}", model_path.display()));
            }
            if !tokenizer_path.exists() {
                return Err(anyhow!(
                    "tokenizer.json not found at {}",
                    tokenizer_path.display()
                ));
            }

            let classes = if labels_path.exists() {
                let raw = std::fs::read_to_string(&labels_path)
                    .with_context(|| format!("failed to read {}", labels_path.display()))?;
                let parsed: LabelsFile = serde_json::from_str(&raw)?;
                parsed.classes
            } else {
                CurationKind::ALL.to_vec()
            };

            let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
                .map_err(|e| anyhow!("failed to load {}: {}", tokenizer_path.display(), e))?;
            tokenizer
                .with_truncation(Some(TruncationParams {
                    max_length: MAX_SEQ_LEN,
                    ..Default::default()
                }))
                .map_err(|e| anyhow!("failed to configure tokenizer truncation: {}", e))?;

            let env = ort::init()
                .build()
                .map_err(|e| anyhow!("ort environment init error: {}", e))?;
            let session = Session::builder(&env)
                .map_err(|e| anyhow!("ort session builder error: {}", e))?
                .commit_from_file(&model_path)
                .map_err(|e| {
                    anyhow!("failed to load ONNX model {}: {}", model_path.display(), e)
                })?;

            Ok(Self {
                session,
                tokenizer,
                classes,
                model_name: "mmbert-curation-int8".to_string(),
            })
        }

        pub fn model_name(&self) -> &str {
            &self.model_name
        }

        pub fn classify(&mut self, text: &str) -> Result<CurationPrediction> {
            let encoding = self
                .tokenizer
                .encode(text, true)
                .map_err(|e| anyhow!("tokenization failed: {}", e))?;

            let input_ids: Vec<i64> = encoding.get_ids().iter().map(|&id| id as i64).collect();
            let attention_mask: Vec<i64> = encoding
                .get_attention_mask()
                .iter()
                .map(|&m| m as i64)
                .collect();
            let seq_len = input_ids.len();

            let ids_tensor = Tensor::from_array(([1usize, seq_len], input_ids))
                .map_err(|e| anyhow!("failed to create input_ids tensor: {}", e))?;
            let mask_tensor = Tensor::from_array(([1usize, seq_len], attention_mask))
                .map_err(|e| anyhow!("failed to create attention_mask tensor: {}", e))?;

            let outputs = self
                .session
                .run(ort::inputs![
                    "input_ids" => ids_tensor,
                    "attention_mask" => mask_tensor,
                ])
                .map_err(|e| anyhow!("ONNX inference failed: {}", e))?;

            let (_, logits) = outputs["logits"]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow!("failed to extract logits tensor: {}", e))?;

            Ok(prediction_from_logits(&self.classes, logits))
        }
    }
}

#[cfg(not(feature = "decision"))]
mod onnx_impl {
    use super::*;
    use anyhow::anyhow;

    pub struct CurationClassifier;

    impl CurationClassifier {
        pub fn load(_model_dir: &Path) -> Result<Self> {
            Err(anyhow!(
                "local ONNX decision model support is opt-in; rebuild with: cargo build --release --features decision"
            ))
        }

        pub fn model_name(&self) -> &str {
            "disabled"
        }

        pub fn classify(&mut self, _text: &str) -> Result<CurationPrediction> {
            Err(anyhow!("decision feature is not enabled"))
        }
    }
}

pub use onnx_impl::CurationClassifier;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn softmax_and_prediction_compute_worth_saving_from_noise_prob() {
        let pred = prediction_from_logits(&CurationKind::ALL, &[3.0, 0.0, 0.0, -2.0]);
        assert_eq!(pred.kind, CurationKind::Decision);
        assert!(pred.confidence > 0.85);
        assert!(pred.worth_saving);
        assert!(pred.worth_saving_prob > 0.95);

        let noise = prediction_from_logits(&CurationKind::ALL, &[-2.0, -2.0, -2.0, 4.0]);
        assert_eq!(noise.kind, CurationKind::Noise);
        assert!(!noise.worth_saving);
        assert!(noise.worth_saving_prob < 0.05);
    }

    #[test]
    fn curate_pending_best_effort_is_silent_noop_when_disabled_or_missing_model() {
        let storage = Storage::open_in_memory().unwrap();
        let mut cfg = Config::for_test(
            PathBuf::from("in_memory.db"),
            PathBuf::from("non_existent_ag"),
        );

        // Disabled via config
        let r1 = curate_pending_best_effort(&storage, &cfg, 10, None).unwrap();
        assert_eq!(r1.classified, 0);

        // Enabled, but model directory does not exist -> silent no-op (no error)
        cfg.auto_curate = true;
        cfg.curation_model_dir = Some(PathBuf::from("/non_existent_curation_model_dir_xyz"));
        assert!(!is_auto_curate_ready(&cfg));
        let r2 = curate_pending_best_effort(&storage, &cfg, 10, None).unwrap();
        assert_eq!(r2.classified, 0);

        // Zero max_events -> silent no-op
        let r3 = curate_pending_best_effort(&storage, &cfg, 0, None).unwrap();
        assert_eq!(r3.classified, 0);
    }

    #[test]
    fn softmax_handles_empty_extreme_and_non_finite_logits() {
        assert!(softmax(&[]).is_empty());

        // Large logits must not overflow to NaN/Inf
        let large = softmax(&[1000.0, 1000.0, 999.0]);
        assert_eq!(large.len(), 3);
        let sum: f32 = large.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
        assert!(large.iter().all(|p| p.is_finite() && *p > 0.0));

        // Non-finite logits fall back safely to uniform distribution
        let nan_probs = softmax(&[f32::NAN, 1.0]);
        assert_eq!(nan_probs, vec![0.5, 0.5]);

        let inf_probs = softmax(&[f32::INFINITY, 0.0]);
        assert_eq!(inf_probs, vec![0.5, 0.5]);
    }

    #[test]
    fn prediction_from_logits_handles_missing_noise_empty_classes_and_boundary() {
        // Empty classes -> safe default (Noise)
        let empty = prediction_from_logits(&[], &[]);
        assert_eq!(empty.kind, CurationKind::Noise);
        assert!(empty.probs.is_empty());

        // Classes without Noise -> noise_prob = 0.0 -> worth_saving = true
        let no_noise = prediction_from_logits(
            &[CurationKind::Decision, CurationKind::Preference],
            &[1.0, 2.0],
        );
        assert_eq!(no_noise.kind, CurationKind::Preference);
        assert!(no_noise.worth_saving);
        assert!((no_noise.worth_saving_prob - 1.0).abs() < 1e-6);

        // Exact 0.5 boundary: equal logits for Decision & Noise -> worth_saving_prob == 0.5 -> true
        let boundary =
            prediction_from_logits(&[CurationKind::Decision, CurationKind::Noise], &[0.0, 0.0]);
        assert!((boundary.worth_saving_prob - 0.5).abs() < 1e-6);
        assert!(boundary.worth_saving);

        // Shorter logits than classes -> missing entries default to 0.0 safely
        let short = prediction_from_logits(
            &[
                CurationKind::Decision,
                CurationKind::Preference,
                CurationKind::Noise,
            ],
            &[2.0],
        );
        assert_eq!(short.kind, CurationKind::Decision);
        assert_eq!(short.probs.len(), 3);
    }

    #[test]
    fn is_model_available_requires_both_onnx_and_tokenizer() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!is_model_available(dir.path()));

        // Only model_int8.onnx -> false
        std::fs::write(dir.path().join("model_int8.onnx"), b"stub").unwrap();
        assert!(!is_model_available(dir.path()));

        // Both model_int8.onnx and tokenizer.json -> true
        std::fs::write(dir.path().join("tokenizer.json"), b"{}").unwrap();
        assert!(is_model_available(dir.path()));

        // Remove onnx, keep only tokenizer -> false
        std::fs::remove_file(dir.path().join("model_int8.onnx")).unwrap();
        assert!(!is_model_available(dir.path()));
    }
}
