//! Certification admission and durable results for the governed target.
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Binding, CaseEvidence, Scope, Suite, digest, faults, required_metrics, valid_digest};
use crate::uar::eval::Runner;

type Metrics = BTreeMap<String, f32>;
const MAX_INPUT: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinnedFile {
    path: PathBuf,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    schema_version: u32,
    receipt_id: Uuid,
    suite: String,
    suite_sha256: String,
    scorer_sha256: String,
    binding_sha256: String,
    reviewed_baseline_sha256: String,
    reference_candidate_sha256: String,
    reference_config_sha256: String,
    measurement_scope_sha256: String,
    review_id: String,
    source_revision: String,
    source_manifest_sha256: String,
    scope: Scope,
    cwd: PathBuf,
    results_dir: PathBuf,
    argv_sha256: String,
    threshold: f32,
    allowed_drops: Metrics,
    source_receipt: Option<PinnedFile>,
    fault_control: Option<PinnedFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    schema_version: u32,
    review_id: String,
    reference_candidate_sha256: String,
    suite: String,
    suite_sha256: String,
    scorer_sha256: String,
    profile: String,
    reference_config_sha256: String,
    measurement_scope_sha256: String,
    allowed_drops: Metrics,
    metrics: Metrics,
}

#[derive(Serialize)]
struct Comparison {
    reference: f32,
    current: Option<f32>,
    delta: Option<f32>,
    allowed_drop: f32,
    regressed: bool,
}

fn json_input<T: serde::de::DeserializeOwned>(bytes: &[u8], code: &'static str) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!(code))
}

fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData,"not a regular file"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() > MAX_INPUT {
        return Err(io::Error::new(io::ErrorKind::InvalidData,"invalid input size or type"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_INPUT+1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT {
        return Err(io::Error::new(io::ErrorKind::InvalidData,"input size exceeded"));
    }
    Ok(bytes)
}

fn environment_path(key: &str) -> Result<PathBuf> {
    std::env::var_os(key).map(PathBuf::from).with_context(|| format!("{key}_missing"))
}

fn pinned(file: &PinnedFile, code: &'static str) -> Result<Vec<u8>> {
    let bytes = read_regular(&file.path).context(code)?;
    ensure!(valid_digest(&file.sha256) && digest(&bytes)==file.sha256, "{code}");
    Ok(bytes)
}

fn candidate_digest() -> Result<String> {
    let path = std::env::current_exe().context("governed_executable_unavailable")?;
    let mut file = File::open(path).context("governed_executable_unavailable")?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64*1024];
    loop {
        let n = file.read(&mut buffer).context("governed_executable_unavailable")?;
        if n == 0 { break; }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn scorer_digest() -> String {
    // Length-delimited source bytes bind observation extraction and both
    // independent scorers. Readers can reproduce this without running UAR.
    let mut hash = Sha256::new();
    hash.update(b"uar.governed.scorers.v1\0");
    for bytes in [include_bytes!("host.rs").as_slice(),include_bytes!("score.rs").as_slice(),include_bytes!("reuse.rs").as_slice()] {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn exact_metrics(values: &Metrics, required: &[&str]) -> bool {
    values.len()==required.len() && required.iter().all(|k| values.get(*k).is_some_and(|v| v.is_finite() && (0.0..=1.0).contains(v)))
}

fn checked_baseline(path: &Path, approval: &Approval, required: &[&str]) -> Result<(String,Baseline)> {
    let bytes = read_regular(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => anyhow::anyhow!("governed_baseline_missing"),
        _ => anyhow::anyhow!("governed_baseline_unreadable"),
    })?;
    let base: Baseline = json_input(&bytes,"governed_baseline_malformed")?;
    ensure!(base.schema_version==1,"governed_baseline_incompatible schema_version");
    for (key, actual, expected) in [
        ("suite",&base.suite,&approval.suite),
        ("suite_sha256",&base.suite_sha256,&approval.suite_sha256),
        ("profile",&base.profile,&approval.scope.profile),
        ("scorer_sha256",&base.scorer_sha256,&approval.scorer_sha256),
        ("measurement_scope_sha256",&base.measurement_scope_sha256,&approval.measurement_scope_sha256),
        ("reference_config_sha256",&base.reference_config_sha256,&approval.reference_config_sha256),
        ("review_id",&base.review_id,&approval.review_id),
        ("reference_candidate_sha256",&base.reference_candidate_sha256,&approval.reference_candidate_sha256),
    ] {
        ensure!(actual==expected,"governed_baseline_incompatible {key}");
    }
    for key in required {
        ensure!(base.metrics.contains_key(*key), "governed_baseline_metric_missing {key}");
    }
    ensure!(exact_metrics(&base.metrics,required) && base.allowed_drops==approval.allowed_drops,
        "governed_baseline_metric_contract");
    let sha = digest(&bytes);
    ensure!(sha==approval.reviewed_baseline_sha256, "governed_baseline_unreviewed_digest");
    ensure!(path.symlink_metadata().is_ok_and(|meta| meta.permissions().readonly()),"governed_baseline_not_read_only");
    Ok((sha,base))
}

fn argv_evidence() -> Result<(Vec<String>,String)> {
    let argv: Vec<String> = std::env::args_os().map(|s| s.into_string().map_err(|_| anyhow::anyhow!("governed_argv_encoding"))).collect::<Result<_>>()?;
    let sha = digest(&serde_json::to_vec(&argv)?);
    // Certification records only the declared local CLI. Config credentials
    // and unrelated global flags never flow into a retained invocation.
    ensure!(argv.get(1).is_some_and(|s| s=="eval") && argv.get(2).is_some_and(|s| s=="run") && argv.len()>=5, "governed_argv_shape");
    let mut args = argv[4..].iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--require-baseline" => (),
            "--threshold" | "--results-dir" => { args.next().context("governed_argv_option_missing")?; }
            _ if arg.starts_with("--threshold=") || arg.starts_with("--results-dir=") => (),
            _ => anyhow::bail!("governed_argv_out_of_scope"),
        }
    }
    Ok((argv,sha))
}

fn compare(cases: &[CaseEvidence], base: &Baseline, required: &[&str]) -> Result<(Metrics,BTreeMap<String,Comparison>,Vec<String>,Vec<String>)> {
    let mut current = Metrics::new();
    for case in cases {
        for s in &case.scores {
            ensure!(s.value.is_finite() && (0.0..=1.0).contains(&s.value) && base.metrics.contains_key(&s.scorer)
                && current.insert(s.scorer.clone(),s.value).is_none(), "governed_current_metric_invalid");
        }
    }
    let mut rows = BTreeMap::new();
    let mut missing=Vec::new();
    let mut regressed=Vec::new();
    for &key in required {
        let reference=base.metrics[key];
        let value=current.get(key).copied();
        let delta=value.map(|v| v-reference);
        let allowed_drop=base.allowed_drops[key];
        let below=delta.is_some_and(|d| d < -allowed_drop);
        if value.is_none() { missing.push(key.to_owned()); }
        if below { regressed.push(key.to_owned()); }
        rows.insert(key.to_owned(), Comparison { reference,current:value,delta,allowed_drop,regressed:below });
    }
    Ok((current,rows,missing,regressed))
}

#[derive(Serialize)]
struct WriteFault {
    stage: &'static str,
    io_error: String,
    publication_uncertain: bool,
    staging_residue: bool,
}

impl WriteFault {
    fn at(stage: &'static str, error: &io::Error) -> Self {
        Self {stage,io_error:format!("{:?}",error.kind()),publication_uncertain:false,staging_residue:false}
    }
}

#[cfg(unix)]
fn same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().ok().zip(path.symlink_metadata().ok()).is_some_and(|(a,b)|
        b.is_file() && a.dev()==b.dev() && a.ino()==b.ino())
}

#[cfg(not(unix))]
fn same_file(_file: &File, _path: &Path) -> bool { false }

/// Stage and sync complete bytes, then publish without replacing an existing
/// leaf. The private directory's sole writer owns both links for this attempt.
fn publish(root: &Path, leaf: &Path, bytes: &[u8]) -> std::result::Result<Option<PathBuf>,WriteFault> {
    let directory=File::open(root).map_err(|e| WriteFault::at("open_directory",&e))?;
    let temp=root.join(format!(".governed-{}.pending",Uuid::new_v4()));
    let mut options=OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file=options.open(&temp).map_err(|e| WriteFault::at("create_staging",&e))?;
    let staged=file.write_all(bytes).and_then(|()| file.sync_all()).map_err(|e| WriteFault::at("sync_staging",&e))
        .and_then(|()| fs::hard_link(&temp,leaf).map_err(|e| WriteFault::at("publish_no_replace",&e)));
    if let Err(mut fault)=staged {
        fault.staging_residue=fs::remove_file(&temp).and_then(|()| directory.sync_all()).is_err();
        return Err(fault);
    }
    if let Err(error)=directory.sync_all() {
        let mut fault=WriteFault::at("sync_publication",&error);
        let removed=same_file(&file,leaf) && fs::remove_file(leaf).is_ok();
        fault.staging_residue=fs::remove_file(&temp).is_err();
        fault.publication_uncertain=!removed || directory.sync_all().is_err();
        return Err(fault);
    }
    // Publication is durable. A later housekeeping failure leaves a private
    // staging link for its owner to retire and cannot undo the scored result.
    let cleanup=fs::remove_file(&temp).and_then(|()| directory.sync_all());
    Ok(cleanup.is_err().then_some(temp))
}

/// The caller has already rejected a seeding or non-strict command before
/// reading configuration, environment credentials or any fixture resource.
pub(in crate::uar::eval) async fn execute(path: &Path, results_dir: &Path, threshold: f32) -> Result<i32> {
    let suite_bytes=read_regular(path).context("governed_suite_unavailable")?;
    let required=required_metrics(&suite_bytes)?;
    let suite: Suite=json_input(&suite_bytes,"governed_suite_invalid")?;
    let approval_pin=PinnedFile {path:environment_path("UAR_GOVERNED_APPROVAL")?,
        sha256:std::env::var("UAR_GOVERNED_APPROVAL_SHA256").context("governed_approval_digest_missing")?};
    let approval_bytes=pinned(&approval_pin,"governed_approval_identity")?;
    let a: Approval=json_input(&approval_bytes,"governed_approval_invalid")?;
    let binding_pin=PinnedFile {path:environment_path("UAR_GOVERNED_BINDING")?,sha256:a.binding_sha256.clone()};
    let binding_bytes=pinned(&binding_pin,"governed_binding_identity")?;
    let binding: Binding=json_input(&binding_bytes,"governed_binding_invalid")?;
    let (argv,argv_sha256)=argv_evidence()?;
    let root=results_dir.canonicalize().context("governed_results_root_unavailable")?;
    ensure!(root.is_dir() && root==a.results_dir && std::env::current_dir()?==a.cwd && argv_sha256==a.argv_sha256,
        "governed_invocation_binding");
    ensure!(a.schema_version==1 && !a.receipt_id.is_nil() && a.suite==suite.name && a.suite_sha256==digest(&suite_bytes)
        && binding.suite_sha256==a.suite_sha256 && a.scorer_sha256==scorer_digest() && a.scope==binding.scope
        && valid_digest(&a.scope.candidate_sha256) && a.scope.candidate_sha256==candidate_digest()?
        && valid_digest(&a.reviewed_baseline_sha256) && valid_digest(&a.reference_candidate_sha256)
        && valid_digest(&a.reference_config_sha256) && valid_digest(&a.measurement_scope_sha256)
        && binding.measurement_scope_sha256==a.measurement_scope_sha256
        && valid_digest(&a.scope.config_sha256) && valid_digest(&a.scope.executor_sha256)
        && !a.scope.b4_attempt_id.is_nil() && !a.scope.profile.is_empty() && !a.review_id.is_empty()
        && valid_digest(&a.source_manifest_sha256) && matches!(a.source_revision.len(),40|64)
        && a.source_revision.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "governed_review_scope_mismatch");
    ensure!(threshold==a.threshold && (0.0..1.0).contains(&threshold) && exact_metrics(&a.allowed_drops,&required)
        && a.allowed_drops.values().all(|d| *d<=threshold),"governed_review_threshold_mismatch");
    let baseline_path=root.join(format!("{}.baseline.json",suite.name));
    let (baseline_sha256,base)=checked_baseline(&baseline_path,&a,&required)?;
    let mut receipt=json!({"schema_version":1,"receipt_id":a.receipt_id,"candidate_sha256":a.scope.candidate_sha256,
        "source_revision":a.source_revision,"source_manifest_sha256":a.source_manifest_sha256,
        "scope":a.scope,"suite":suite.name,"suite_sha256":a.suite_sha256,"scorer_sha256":a.scorer_sha256,
        "baseline_sha256":baseline_sha256,"reference_candidate_sha256":base.reference_candidate_sha256,
        "reference_config_sha256":a.reference_config_sha256,"measurement_scope_sha256":a.measurement_scope_sha256,
        "review_id":a.review_id,"approval_sha256":approval_pin.sha256,"binding_sha256":a.binding_sha256,
        "argv":argv,"argv_sha256":argv_sha256,"cwd":a.cwd,"results_dir":root,"allowed_drops":a.allowed_drops,
        "started_at":chrono::Utc::now().to_rfc3339()});
    let code = match (&a.source_receipt,&a.fault_control) {
        (None,None) => {
            let collection=Runner.run_governed(&suite_bytes,&binding_bytes).await?;
            let cases=collection.cases;
            receipt["cases"]=serde_json::to_value(&cases)?;
            let failed=cases.iter().flat_map(|c| &c.scores).filter(|s| s.value!=1.0)
                .map(|s| &s.scorer).collect::<Vec<_>>();
            receipt["failed_predicates"]=json!(failed);
            receipt["collection_failure"]=json!(collection.failure);
            match compare(&cases,&base,&required) {
                Ok((scores,comparison,missing,regressed)) => {
                    let (verdict,status)=if collection.failure.is_some() { ("governed_collection_incomplete",2) }
                        else if !missing.is_empty() { ("governed_current_metric_missing",1) }
                        else if !regressed.is_empty() { ("regression",1) }
                        else if !failed.is_empty() { ("governed_predicate_failed",1) }
                        else { ("pass",0) };
                    receipt["scores"]=json!(scores);
                    receipt["comparison"]=json!(comparison);
                    receipt["missing_metrics"]=json!(missing);
                    receipt["regressed_metrics"]=json!(regressed);
                    receipt["verdict"]=json!(verdict);
                    status
                }
                Err(_) => {
                    receipt["verdict"]=json!("governed_current_metric_invalid");
                    2
                }
            }
        }
        (Some(source),Some(control)) => {
            let source_bytes=pinned(source,"governed_fault_source_identity")?;
            let original: Value=json_input(&source_bytes,"governed_fault_source_invalid")?;
            for key in ["scope","source_revision","source_manifest_sha256","suite","suite_sha256","scorer_sha256","candidate_sha256","reference_candidate_sha256",
                "baseline_sha256","reference_config_sha256","measurement_scope_sha256","binding_sha256","allowed_drops","review_id"] {
                ensure!(original.get(key)==receipt.get(key),"governed_fault_source_scope {key}");
            }
            ensure!(original["verdict"]=="pass" && original["exit_code"]==0
                && original["receipt_id"]!=receipt["receipt_id"], "governed_fault_source_verdict");
            let proof=faults::evaluate(&pinned(control,"governed_fault_control_identity")?,&original,&source.sha256)?;
            let mut cases:Vec<CaseEvidence>=serde_json::from_value(original["cases"].clone())
                .map_err(|_| anyhow::anyhow!("governed_fault_source_cases_invalid"))?;
            ensure!(cases.iter().map(|c| c.case).eq(suite.cases.iter().map(|c| c.id)), "governed_fault_source_case_scope");
            for row in &cases {
                ensure!(row.rescore()?==row.scores && row.scores.iter().all(|s| s.value==1.0),"governed_fault_source_score_mismatch");
            }
            let (source_scores,_,source_missing,source_regression)=compare(&cases,&base,&required)?;
            ensure!(source_missing.is_empty() && source_regression.is_empty() && json!(source_scores)==original["scores"],
                "governed_fault_source_comparison");
            let changed=cases.iter_mut().find(|c| c.case==proof.case).context("governed_fault_case_missing")?;
            changed.scores.clone_from(&proof.changed_scores);
            let (scores,comparison,missing,regressed)=compare(&cases,&base,&required)?;
            ensure!(missing.is_empty() && regressed.len()==1 && regressed[0]==proof.failing_metric, "governed_fault_threshold_not_reached");
            receipt["scores"]=json!(scores);
            receipt["comparison"]=json!(comparison);
            receipt["missing_metrics"]=json!(missing);
            receipt["regressed_metrics"]=json!(regressed);
            receipt["failed_predicates"]=json!([proof.failing_metric]);
            receipt["fault"]=serde_json::to_value(proof)?;
            receipt["verdict"]=json!("seeded_regression");
            1
        }
        _ => anyhow::bail!("governed_fault_binding_incomplete"),
    };
    let unchanged=read_regular(&baseline_path).is_ok_and(|bytes| digest(&bytes)==baseline_sha256);
    let code=if unchanged { code } else { receipt["verdict"]=json!("governed_baseline_changed"); 2 };
    receipt["finished_at"]=json!(chrono::Utc::now().to_rfc3339());
    receipt["exit_code"]=json!(code);
    let leaf=root.join(format!("{}.{}.json",suite.name,a.receipt_id));
    let bytes=serde_json::to_vec(&receipt)?;
    for source in binding.cases.values() {
        if let super::Source::Live(live)=source && live.privacy_marker_sha256.is_some() {
            let marker=format!("UAR-EVAL06-PRIVATE:{}", live.attempt_id);
            ensure!(!bytes.windows(marker.len()).any(|window| window==marker.as_bytes()),"governed_receipt_privacy_refusal");
        }
    }
    let staging_residue=match publish(&root,&leaf,&bytes) {
        Ok(residue) => residue,
        Err(error) => {
        let ids: Vec<_> = receipt["cases"].as_array().into_iter().flatten().map(|c| json!({"case":c["case"],"run_id":c["run_id"],"terminal_status":c.pointer("/observations/status")})).collect();
        eprintln!("{}",json!({"code":"governed_receipt_write_failed","receipt_id":a.receipt_id,"destination":leaf,
            "write_fault":error,"scorer_sha256":a.scorer_sha256,"baseline_sha256":baseline_sha256,"scored_verdict":receipt["verdict"],"case_runs":ids,"collection_failure":receipt["collection_failure"],"exit_code":2}));
        return Ok(2);
        }
    };
    println!("{}",json!({"receipt":leaf,"private_staging_residue":staging_residue,"receipt_sha256":digest(&bytes),"verdict":receipt["verdict"],
        "missing_metrics":receipt["missing_metrics"],"failed_predicates":receipt["failed_predicates"],
        "regressed_metrics":receipt["regressed_metrics"],"exit_code":code}));
    Ok(code)
}
