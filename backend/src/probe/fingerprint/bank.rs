//! ModelTrace 指纹库（`static/data/unified_bank.json`）的读取、解码与校验
//!
//! 同时支持 ModelTrace v6（`v6_portable`）与历史版本（`robust`）两种格式。

use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::{ALIASES, DIMENSION, ORDERED_DIMENSION};

/// 内置的一份指纹库，GitHub 同步失败或关闭同步时使用
pub const EMBEDDED_BANK: &[u8] = include_bytes!("../../../data/unified_bank.json");
/// 内置指纹库对应的 ModelTrace 提交
pub const EMBEDDED_COMMIT: &str = "09a0ae5009d943aa6cb5dd3c914b83b7e70826ac";

const AR_A0_MIN_LEN: usize = 20;
const THETA_LEN: usize = 13;
const PV_COUNT: usize = 5;
const VMF_COUNT: usize = 6;
const PV_DIMS: [usize; PV_COUNT] = [195, 1536, 1148, 2562, 1583];
const VMF_DIMS: [usize; VMF_COUNT] = [1148, 162, 975, 830, 1065, 2207];
const KR_DIM: usize = 3246;
const REF_ET_C_DIM: usize = 225;
const REF_ET_G_DIM: usize = 436;
const REF_ET_W1_DIM: usize = 124;
const REF_ET_W2_DIM: usize = 537;

/// 指纹库；v6 使用压缩二进制张量引擎，旧版使用稳健质心引擎
#[derive(Debug)]
pub struct Bank {
    pub models: Vec<BankModel>,
    pub(super) engine: Engine,
    pub(super) calibration: HashMap<String, Calibration>,
}

#[derive(Debug)]
pub(super) enum Engine {
    V6(Box<V6Bank>),
    Legacy(Box<Robust>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct BankModel {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub family: String,
    #[serde(default)]
    pub family_name: String,
    pub counts: Vec<f64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Calibration {
    pub beta: f64,
    pub cv_accuracy: f64,
}

#[derive(Debug, Deserialize)]
pub(super) struct Robust {
    pub(super) hellinger: Hellinger,
    #[serde(default)]
    pub(super) ordered_blocks: Option<OrderedBlocks>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Hellinger {
    pub(super) feature_mean: Vec<f64>,
    pub(super) feature_scale: Vec<f64>,
    #[serde(default)]
    pub(super) nuisance_basis: Vec<Vec<f64>>,
    pub(super) centroids: Vec<Vec<f64>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct OrderedBlocks {
    #[serde(default)]
    pub(super) weight: f64,
    pub(super) feature_mean: Vec<f64>,
    pub(super) feature_scale: Vec<f64>,
    #[serde(default)]
    pub(super) nuisance_basis: Vec<Vec<f64>>,
    pub(super) centroids: Vec<Vec<f64>>,
    #[serde(default)]
    pub(super) environment_centroids: Vec<Vec<Vec<f64>>>,
}

#[derive(Debug)]
pub(super) struct QuantMatrix {
    pub(super) rows: usize,
    pub(super) cols: usize,
    pub(super) data: Vec<f64>,
}

#[derive(Debug)]
pub(super) struct PsiSpline {
    pub(super) x_max: f64,
    pub(super) y: Vec<f64>,
    pub(super) dy: Vec<f64>,
}

#[derive(Debug)]
pub(super) struct V6Pv {
    pub(super) mu0: Vec<f64>,
    pub(super) sc: Vec<f64>,
    pub(super) u_cot: Vec<f64>,
    pub(super) damp_c: f64,
    pub(super) w1: QuantMatrix,
    pub(super) q1: Arc<QuantMatrix>,
    pub(super) b1: Vec<f64>,
    pub(super) r1: f64,
    pub(super) w3: QuantMatrix,
    pub(super) q3: Arc<QuantMatrix>,
    pub(super) b3: Vec<f64>,
    pub(super) r3: f64,
    pub(super) shared_q: bool,
}

#[derive(Debug)]
pub(super) struct V6OpenEst {
    pub(super) kap1: Vec<f64>,
    pub(super) ln1: Vec<f64>,
    pub(super) kap3: Vec<f64>,
    pub(super) ln3: Vec<f64>,
    pub(super) kh1: Vec<f64>,
    pub(super) lnh1: Vec<f64>,
    pub(super) kh3: Vec<f64>,
    pub(super) lnh3: Vec<f64>,
}

#[derive(Debug)]
pub(super) struct V6Vmf {
    pub(super) r: usize,
    pub(super) mu0: Vec<f64>,
    pub(super) sc: Vec<f64>,
    pub(super) p_proj: QuantMatrix,
    pub(super) offset_sub: Vec<f64>,
    pub(super) m_unit_base: Vec<f64>,
    pub(super) kappa_c: Vec<f64>,
    pub(super) rho_c: Vec<f64>,
    pub(super) rho_sib: Vec<f64>,
    pub(super) eff_n: Vec<f64>,
    pub(super) open_est: V6OpenEst,
}

#[derive(Debug)]
pub(super) struct V6KrMm {
    pub(super) n_lm: usize,
    pub(super) bw: f64,
    pub(super) mu: Vec<f64>,
    pub(super) sd: Vec<f64>,
    pub(super) p_krr: QuantMatrix,
    pub(super) z_lm: QuantMatrix,
    pub(super) alpha_rbf: Vec<f64>,
    pub(super) alpha_lap: Vec<f64>,
    pub(super) h_rbf: QuantMatrix,
    pub(super) h_lap: QuantMatrix,
}

#[derive(Debug)]
pub(super) struct V6RefEtPair {
    pub(super) a: usize,
    pub(super) b: usize,
    pub(super) w1: Vec<f64>,
    pub(super) m1: Vec<f64>,
    pub(super) w_map: HashMap<i32, f64>,
    pub(super) emid: f64,
    pub(super) w2: Vec<f64>,
    pub(super) m2: Vec<f64>,
    pub(super) mu_a: Vec<f64>,
    pub(super) mu_b: Vec<f64>,
    pub(super) var2: Vec<f64>,
    pub(super) rel: f64,
}

#[derive(Debug)]
pub(super) struct V6RefEt {
    pub(super) mu_c: Vec<f64>,
    pub(super) sc_c: Vec<f64>,
    pub(super) mu_g: Vec<f64>,
    pub(super) sc_g: Vec<f64>,
    pub(super) pairs: Vec<V6RefEtPair>,
}

#[derive(Debug)]
pub(super) struct V6SrefScaler {
    pub(super) mu: Vec<f64>,
    pub(super) sc: Vec<f64>,
    pub(super) uc: Vec<f64>,
    pub(super) dmps: Vec<f64>,
    pub(super) rc: usize,
}

#[derive(Debug)]
pub(super) struct V6SrefPair {
    pub(super) a: usize,
    pub(super) b: usize,
    pub(super) ws: Vec<Vec<f64>>,
    pub(super) mids: Vec<Vec<f64>>,
    pub(super) w_map: HashMap<i32, f64>,
    pub(super) emid_s: f64,
    pub(super) bias: f64,
    pub(super) rel: f64,
}

#[derive(Debug)]
pub(super) struct V6SrefB4 {
    pub(super) scalers: Vec<V6SrefScaler>,
    pub(super) pairs: Vec<V6SrefPair>,
}

#[derive(Debug)]
pub(super) struct V6Bank {
    pub(super) m: usize,
    pub(super) present_sources: Vec<String>,
    pub(super) model_to_src: Vec<usize>,
    pub(super) hazard: Vec<f64>,
    pub(super) ar_b0: Vec<f64>,
    pub(super) ar_a0: Vec<f64>,
    pub(super) ar_m_base: OnceLock<Vec<f64>>,
    pub(super) rv_coefs: Vec<f64>,
    pub(super) rv_shared: Vec<f64>,
    pub(super) psi_splines: HashMap<usize, PsiSpline>,
    pub(super) pvs: Vec<V6Pv>,
    pub(super) vmfs: Vec<V6Vmf>,
    pub(super) kr_mm: V6KrMm,
    pub(super) ref_et: V6RefEt,
    pub(super) sref_b4: V6SrefB4,
    pub(super) theta_1: Vec<f64>,
    pub(super) theta_3: Vec<f64>,
    pub(super) tau_1: f64,
    pub(super) tau_2: f64,
    pub(super) tau_3: f64,
}

#[derive(Deserialize)]
struct RawBank {
    models: Vec<BankModel>,
    #[serde(default)]
    v6_portable: Option<RawV6Portable>,
    #[serde(default)]
    robust: Option<Robust>,
    #[serde(default)]
    calibration: HashMap<String, RawCalibration>,
}

#[derive(Deserialize)]
struct RawCalibration {
    beta: f64,
    #[serde(default)]
    cv_accuracy: Option<f64>,
}

#[derive(Deserialize)]
struct RawQuantMat {
    shape: [usize; 2],
    #[serde(default)]
    bits: Option<u8>,
    scales: String,
    data: String,
}

#[derive(Deserialize)]
struct RawPsiSpline {
    x_max: f64,
    y: Value,
    dy: Value,
}

#[derive(Deserialize)]
struct RawV6Pv {
    mu0: Value,
    sc: Value,
    u_cot: Value,
    damp_c: f64,
    #[serde(rename = "Q")]
    q: Option<RawQuantMat>,
    #[serde(rename = "Q1")]
    q1: Option<RawQuantMat>,
    #[serde(rename = "W1")]
    w1: RawQuantMat,
    b1: Value,
    r1: f64,
    #[serde(rename = "Q3")]
    q3: Option<RawQuantMat>,
    #[serde(rename = "W3")]
    w3: RawQuantMat,
    b3: Value,
    r3: f64,
}

#[derive(Deserialize)]
struct RawV6Vmf {
    r: usize,
    mu0: Value,
    sc: Value,
    #[serde(rename = "P_proj")]
    p_proj: RawQuantMat,
    offset_sub: Value,
    #[serde(rename = "M_unit_base")]
    m_unit_base: Value,
    kappa_c: Value,
    rho_c: Value,
    rho_sib: Value,
    eff_n: Value,
    open_est: HashMap<String, Value>,
}

#[derive(Deserialize)]
struct RawV6KrMm {
    n_lm: usize,
    bw: f64,
    mu: Value,
    sd: Value,
    #[serde(rename = "P_krr")]
    p_krr: RawQuantMat,
    #[serde(rename = "Z_lm")]
    z_lm: RawQuantMat,
    alpha_rbf: Value,
    alpha_lap: Value,
    #[serde(rename = "H_rbf")]
    h_rbf: RawQuantMat,
    #[serde(rename = "H_lap")]
    h_lap: RawQuantMat,
}

#[derive(Deserialize)]
struct RawV6RefPair {
    a: usize,
    b: usize,
    w1: Value,
    m1: Value,
    wi: String,
    wv: Value,
    emid: f64,
    w2: Value,
    m2: Value,
    mu_a: Value,
    mu_b: Value,
    var2: Value,
    rel: f64,
}

#[derive(Deserialize)]
struct RawV6RefEt {
    mu_c: Value,
    sc_c: Value,
    mu_g: Value,
    sc_g: Value,
    pairs: Vec<RawV6RefPair>,
}

#[derive(Deserialize)]
struct RawV6SrefScaler {
    mu: Value,
    sc: Value,
    uc: Value,
    dmp: Value,
    #[serde(default)]
    rc: Option<usize>,
}

#[derive(Deserialize)]
struct RawV6SrefPair {
    a: usize,
    b: usize,
    ws: Vec<Value>,
    mids: Vec<Value>,
    wi: String,
    wv: Value,
    emid_s: f64,
    bias: f64,
    rel: f64,
}

#[derive(Deserialize)]
struct RawV6SrefB4 {
    scalers: Vec<RawV6SrefScaler>,
    pairs: Vec<RawV6SrefPair>,
}

#[derive(Deserialize)]
struct RawV6Portable {
    #[serde(rename = "M")]
    m: usize,
    present_sources: Vec<String>,
    hazard: Value,
    ar_b0: Value,
    ar_a0: Value,
    rv_coefs: Value,
    rv_shared: Value,
    psi_splines: HashMap<String, RawPsiSpline>,
    pvs: Vec<RawV6Pv>,
    vmfs: Vec<RawV6Vmf>,
    kr_mm: RawV6KrMm,
    ref_et: RawV6RefEt,
    sref_b4: RawV6SrefB4,
    theta_1: Value,
    theta_3: Value,
    tau_1: f64,
    #[serde(default)]
    tau_2: Option<f64>,
    tau_3: f64,
}

impl Bank {
    /// 解析并校验评分代码会索引到的每个维度，坏库在加载时失败而不是评分时越界
    ///
    /// # Errors
    /// JSON 无效、Base64 损坏或维度不一致时返回说明
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let raw: RawBank = serde_json::from_slice(data)
            .map_err(|error| format!("指纹库不是有效 JSON：{error}"))?;
        let bank = Self::from_raw(raw).map_err(|error| format!("指纹库无效：{error}"))?;
        Ok(bank)
    }

    /// 解析内置的指纹库
    ///
    /// # Panics
    /// 内置文件损坏时，由单元测试保证不会发生
    #[must_use]
    pub fn embedded() -> Self {
        Self::parse(EMBEDDED_BANK).expect("embedded fingerprint bank is valid")
    }

    /// 库里有没有这个模型
    #[must_use]
    pub fn has_model(&self, id: &str) -> bool {
        self.models.iter().any(|model| model.id == id)
    }

    /// 优先直接匹配库内模型；库里没有再按 `ALIASES` 回退
    #[must_use]
    pub fn resolve_model<'a>(&self, model: &'a str) -> &'a str {
        if self.has_model(model) {
            return model;
        }
        ALIASES
            .iter()
            .find(|(alias, _)| *alias == model)
            .map_or(model, |(_, target)| *target)
    }

    /// 当前指纹库真正需要启用的别名：库里尚无 `alias` 但有 `target`
    #[must_use]
    pub fn active_aliases(&self) -> Vec<(&'static str, &'static str)> {
        ALIASES
            .iter()
            .copied()
            .filter(|(alias, target)| !self.has_model(alias) && self.has_model(target))
            .collect()
    }

    /// 是否使用 v6 算法引擎
    #[must_use]
    pub fn is_v6(&self) -> bool {
        matches!(self.engine, Engine::V6(_))
    }

    fn from_raw(raw: RawBank) -> Result<Self, String> {
        let n = raw.models.len();
        if n == 0 {
            return Err("没有模型".into());
        }
        for model in &raw.models {
            if model.counts.len() != DIMENSION {
                return Err(format!(
                    "模型 {} 的 counts 有 {} 项，应为 {DIMENSION}",
                    model.id,
                    model.counts.len()
                ));
            }
            check_finite_slice("counts", &model.counts)?;
        }

        let calibration: HashMap<String, Calibration> = raw
            .calibration
            .into_iter()
            .map(|(k, c)| {
                let cv_accuracy = c.cv_accuracy.filter(|v| v.is_finite()).unwrap_or(0.0);
                (
                    k,
                    Calibration {
                        beta: c.beta,
                        cv_accuracy,
                    },
                )
            })
            .collect();

        let engine = if let Some(v6_raw) = raw.v6_portable {
            for (key, cal) in &calibration {
                if !cal.beta.is_finite() || cal.beta <= 0.0 {
                    return Err(format!("calibration[{key}].beta 必须为正数"));
                }
            }
            Engine::V6(Box::new(V6Bank::from_raw(v6_raw, &raw.models)?))
        } else if let Some(robust) = raw.robust {
            validate_legacy(&robust, n, &calibration)?;
            Engine::Legacy(Box::new(robust))
        } else {
            return Err("缺少 v6_portable 或 robust 算法数据".into());
        };

        Ok(Self {
            models: raw.models,
            engine,
            calibration,
        })
    }
}

fn validate_legacy(
    robust: &Robust,
    n: usize,
    calibration: &HashMap<String, Calibration>,
) -> Result<(), String> {
    let h = &robust.hellinger;
    if h.feature_mean.len() != DIMENSION || h.feature_scale.len() != DIMENSION {
        return Err(format!("hellinger 特征均值/尺度应为 {DIMENSION} 项"));
    }
    check_matrix(
        "hellinger nuisance_basis",
        &h.nuisance_basis,
        None,
        DIMENSION,
    )?;
    check_matrix("hellinger centroids", &h.centroids, Some(n), DIMENSION)?;
    if let Some(ob) = &robust.ordered_blocks {
        if ob.feature_mean.len() != ORDERED_DIMENSION || ob.feature_scale.len() != ORDERED_DIMENSION
        {
            return Err(format!(
                "ordered_blocks 特征均值/尺度应为 {ORDERED_DIMENSION} 项"
            ));
        }
        check_matrix(
            "ordered_blocks nuisance_basis",
            &ob.nuisance_basis,
            None,
            ORDERED_DIMENSION,
        )?;
        check_matrix(
            "ordered_blocks centroids",
            &ob.centroids,
            Some(n),
            ORDERED_DIMENSION,
        )?;
        for (i, env) in ob.environment_centroids.iter().enumerate() {
            check_matrix(
                &format!("ordered_blocks environment_centroids[{i}]"),
                env,
                Some(n),
                ORDERED_DIMENSION,
            )?;
        }
        if ob.weight != 0.0 && ob.environment_centroids.is_empty() {
            return Err("ordered_blocks 有权重但没有 environment_centroids".into());
        }
    }
    for key in ["1", "2", "3"] {
        match calibration.get(key) {
            None => return Err(format!("缺少 calibration[{key}]")),
            Some(c) if c.beta <= 0.0 || !c.beta.is_finite() => {
                return Err(format!("calibration[{key}].beta 必须为正数"));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

impl V6Bank {
    fn from_raw(raw: RawV6Portable, models: &[BankModel]) -> Result<Self, String> {
        let m = raw.m;
        if m < 2 || m != models.len() || raw.present_sources.len() != m {
            return Err(format!(
                "v6_portable.M={m}、models.len()={}、present_sources.len()={} 不一致",
                models.len(),
                raw.present_sources.len()
            ));
        }
        let mut src_index = HashMap::with_capacity(m);
        for (idx, src) in raw.present_sources.iter().enumerate() {
            if src_index.insert(src.as_str(), idx).is_some() {
                return Err(format!("v6_portable.present_sources 重复：{src}"));
            }
        }
        let mut model_to_src = Vec::with_capacity(m);
        for model in models {
            let idx = src_index
                .get(model.id.as_str())
                .ok_or_else(|| format!("v6_portable.present_sources 缺少模型 {}", model.id))?;
            model_to_src.push(*idx);
        }

        let hazard = unpack_f64_exact("v6_portable.hazard", &raw.hazard, DIMENSION)?;
        let ar_b0 = unpack_f64_exact("v6_portable.ar_b0", &raw.ar_b0, DIMENSION)?;
        let ar_a0 = unpack_f64("v6_portable.ar_a0", &raw.ar_a0)?;
        if ar_a0.len() < AR_A0_MIN_LEN {
            return Err(format!(
                "v6_portable.ar_a0 有 {} 项，应不少于 {AR_A0_MIN_LEN}",
                ar_a0.len()
            ));
        }
        let rv_coefs = unpack_f64_exact("v6_portable.rv_coefs", &raw.rv_coefs, m * DIMENSION)?;
        let rv_shared = unpack_f64_exact("v6_portable.rv_shared", &raw.rv_shared, DIMENSION)?;

        let mut psi_splines = HashMap::with_capacity(raw.psi_splines.len());
        for (k_str, raw_sp) in raw.psi_splines {
            let k: usize = k_str
                .parse()
                .map_err(|_| format!("v6_portable.psi_splines 键名无效：{k_str}"))?;
            if !raw_sp.x_max.is_finite() || raw_sp.x_max <= 0.0 {
                return Err(format!("v6_portable.psi_splines[{k}].x_max 无效"));
            }
            let y = unpack_f64("v6_portable.psi_splines.y", &raw_sp.y)?;
            let dy = unpack_f64("v6_portable.psi_splines.dy", &raw_sp.dy)?;
            if y.len() < 2 || y.len() != dy.len() {
                return Err(format!("v6_portable.psi_splines[{k}] y/dy 长度无效"));
            }
            psi_splines.insert(
                k,
                PsiSpline {
                    x_max: raw_sp.x_max,
                    y,
                    dy,
                },
            );
        }

        let pair_count = m * (m - 1) / 2;
        if raw.pvs.len() != PV_COUNT {
            return Err(format!("v6_portable.pvs 应有 {PV_COUNT} 项"));
        }
        let mut pvs = Vec::with_capacity(PV_COUNT);
        for (i, raw_pv) in raw.pvs.into_iter().enumerate() {
            pvs.push(decode_pv(i, raw_pv, PV_DIMS[i], pair_count)?);
        }

        if raw.vmfs.len() != VMF_COUNT {
            return Err(format!("v6_portable.vmfs 应有 {VMF_COUNT} 项"));
        }
        let mut vmfs = Vec::with_capacity(VMF_COUNT);
        for (i, raw_vmf) in raw.vmfs.into_iter().enumerate() {
            let vmf = decode_vmf(i, raw_vmf, VMF_DIMS[i], m)?;
            if !psi_splines.contains_key(&vmf.r) {
                return Err(format!("v6_portable.psi_splines 缺少 r={}", vmf.r));
            }
            vmfs.push(vmf);
        }

        let kr_mm = decode_kr_mm(raw.kr_mm, m)?;
        let ref_et = decode_ref_et(raw.ref_et, m)?;
        let sref_b4 = decode_sref_b4(raw.sref_b4, m)?;

        let theta_1 = unpack_f64("v6_portable.theta_1", &raw.theta_1)?;
        let theta_3 = unpack_f64("v6_portable.theta_3", &raw.theta_3)?;
        if theta_1.len() < THETA_LEN || theta_3.len() < THETA_LEN {
            return Err(format!("v6_portable.theta_1/3 长度不足 {THETA_LEN}"));
        }
        if !raw.tau_1.is_finite() || !raw.tau_3.is_finite() {
            return Err("v6_portable.tau_1/3 非有限数".into());
        }
        let tau_2 = raw.tau_2.unwrap_or(0.5 * (raw.tau_1 + raw.tau_3));
        if !tau_2.is_finite() {
            return Err("v6_portable.tau_2 非有限数".into());
        }

        Ok(Self {
            m,
            present_sources: raw.present_sources,
            model_to_src,
            hazard,
            ar_b0,
            ar_a0,
            ar_m_base: OnceLock::new(),
            rv_coefs,
            rv_shared,
            psi_splines,
            pvs,
            vmfs,
            kr_mm,
            ref_et,
            sref_b4,
            theta_1,
            theta_3,
            tau_1: raw.tau_1,
            tau_2,
            tau_3: raw.tau_3,
        })
    }
}

fn decode_pv(
    idx: usize,
    raw: RawV6Pv,
    expected_dim: usize,
    pair_count: usize,
) -> Result<V6Pv, String> {
    let prefix = format!("v6_portable.pvs[{idx}]");
    let mu0 = unpack_f64_exact(&format!("{prefix}.mu0"), &raw.mu0, expected_dim)?;
    let sc = unpack_f64_exact(&format!("{prefix}.sc"), &raw.sc, expected_dim)?;
    let u_cot = unpack_f64_exact(&format!("{prefix}.u_cot"), &raw.u_cot, expected_dim)?;
    check_nonzero_scale(&format!("{prefix}.sc"), &sc)?;
    if !raw.damp_c.is_finite() || !raw.r1.is_finite() || !raw.r3.is_finite() {
        return Err(format!("{prefix} 存在非有限标量"));
    }

    let (q1, q3, shared_q) = if let Some(q) = raw.q {
        let shared = Arc::new(unpack_mat_i16(&format!("{prefix}.Q"), &q)?);
        (Arc::clone(&shared), shared, true)
    } else {
        let raw_q1 = raw.q1.ok_or_else(|| format!("{prefix} 缺少 Q 与 Q1"))?;
        let raw_q3 = raw.q3.ok_or_else(|| format!("{prefix} 缺少 Q 与 Q3"))?;
        (
            Arc::new(unpack_mat_i16(&format!("{prefix}.Q1"), &raw_q1)?),
            Arc::new(unpack_mat_i16(&format!("{prefix}.Q3"), &raw_q3)?),
            false,
        )
    };

    let w1 = unpack_mat_i16(&format!("{prefix}.W1"), &raw.w1)?;
    let w3 = unpack_mat_i16(&format!("{prefix}.W3"), &raw.w3)?;
    let b1 = unpack_f64_exact(&format!("{prefix}.b1"), &raw.b1, pair_count)?;
    let b3 = unpack_f64_exact(&format!("{prefix}.b3"), &raw.b3, pair_count)?;

    if q1.cols != expected_dim || q3.cols != expected_dim {
        return Err(format!("{prefix}.Q 列数应为 {expected_dim}"));
    }
    if w1.cols != q1.rows || w1.rows != pair_count {
        return Err(format!("{prefix}.W1 维度不匹配"));
    }
    if w3.cols != q3.rows || w3.rows != pair_count {
        return Err(format!("{prefix}.W3 维度不匹配"));
    }

    Ok(V6Pv {
        mu0,
        sc,
        u_cot,
        damp_c: raw.damp_c,
        w1,
        q1,
        b1,
        r1: raw.r1,
        w3,
        q3,
        b3,
        r3: raw.r3,
        shared_q,
    })
}

fn decode_vmf(
    idx: usize,
    mut raw: RawV6Vmf,
    expected_dim: usize,
    m: usize,
) -> Result<V6Vmf, String> {
    let prefix = format!("v6_portable.vmfs[{idx}]");
    let r = raw.r;
    if r == 0 {
        return Err(format!("{prefix}.r 不能为 0"));
    }
    let mu0 = unpack_f64_exact(&format!("{prefix}.mu0"), &raw.mu0, expected_dim)?;
    let sc = unpack_f64_exact(&format!("{prefix}.sc"), &raw.sc, expected_dim)?;
    check_nonzero_scale(&format!("{prefix}.sc"), &sc)?;

    let p_proj = unpack_mat_i16(&format!("{prefix}.P_proj"), &raw.p_proj)?;
    if p_proj.rows != r || p_proj.cols != expected_dim {
        return Err(format!("{prefix}.P_proj 维度应为 [{r}, {expected_dim}]"));
    }

    let offset_sub = unpack_f64_exact(&format!("{prefix}.offset_sub"), &raw.offset_sub, r)?;
    let m_unit_base = unpack_f64_exact(&format!("{prefix}.M_unit_base"), &raw.m_unit_base, m * r)?;
    let kappa_c = unpack_f64_exact(&format!("{prefix}.kappa_c"), &raw.kappa_c, m)?;
    let rho_c = unpack_f64_exact(&format!("{prefix}.rho_c"), &raw.rho_c, m)?;
    let rho_sib = unpack_f64_exact(&format!("{prefix}.rho_sib"), &raw.rho_sib, m)?;
    let eff_n = unpack_f64_exact(&format!("{prefix}.eff_n"), &raw.eff_n, m)?;

    let mut take_open = |key: &str| -> Result<Vec<f64>, String> {
        let val = raw
            .open_est
            .remove(key)
            .ok_or_else(|| format!("{prefix}.open_est 缺少 {key}"))?;
        unpack_f64_exact(&format!("{prefix}.open_est.{key}"), &val, m)
    };
    let open_est = V6OpenEst {
        kap1: take_open("kap1")?,
        ln1: take_open("ln1")?,
        kap3: take_open("kap3")?,
        ln3: take_open("ln3")?,
        kh1: take_open("kh1")?,
        lnh1: take_open("lnh1")?,
        kh3: take_open("kh3")?,
        lnh3: take_open("lnh3")?,
    };

    Ok(V6Vmf {
        r,
        mu0,
        sc,
        p_proj,
        offset_sub,
        m_unit_base,
        kappa_c,
        rho_c,
        rho_sib,
        eff_n,
        open_est,
    })
}

fn decode_kr_mm(raw: RawV6KrMm, m: usize) -> Result<V6KrMm, String> {
    let prefix = "v6_portable.kr_mm";
    let n_lm = raw.n_lm;
    if n_lm == 0 || !raw.bw.is_finite() || raw.bw <= 0.0 {
        return Err(format!("{prefix} 的 n_lm 或 bw 无效"));
    }
    let mu = unpack_f64_exact(&format!("{prefix}.mu"), &raw.mu, KR_DIM)?;
    let sd = unpack_f64_exact(&format!("{prefix}.sd"), &raw.sd, KR_DIM)?;
    check_nonzero_scale(&format!("{prefix}.sd"), &sd)?;
    let p_krr = unpack_mat_i16(&format!("{prefix}.P_krr"), &raw.p_krr)?;
    if p_krr.cols != KR_DIM {
        return Err(format!("{prefix}.P_krr 列数应为 {KR_DIM}"));
    }
    let z_lm = unpack_mat_i16(&format!("{prefix}.Z_lm"), &raw.z_lm)?;
    if z_lm.rows != n_lm || z_lm.cols != p_krr.rows {
        return Err(format!("{prefix}.Z_lm 维度不匹配"));
    }
    let alpha_rbf = unpack_f64_exact(&format!("{prefix}.alpha_rbf"), &raw.alpha_rbf, n_lm * m)?;
    let alpha_lap = unpack_f64_exact(&format!("{prefix}.alpha_lap"), &raw.alpha_lap, n_lm * m)?;
    let h_rbf = unpack_mat_i16(&format!("{prefix}.H_rbf"), &raw.h_rbf)?;
    let h_lap = unpack_mat_i16(&format!("{prefix}.H_lap"), &raw.h_lap)?;
    if h_rbf.rows != n_lm || h_rbf.cols != n_lm || h_lap.rows != n_lm || h_lap.cols != n_lm {
        return Err(format!("{prefix}.H_rbf/H_lap 维度不匹配"));
    }
    Ok(V6KrMm {
        n_lm,
        bw: raw.bw,
        mu,
        sd,
        p_krr,
        z_lm,
        alpha_rbf,
        alpha_lap,
        h_rbf,
        h_lap,
    })
}

fn decode_ref_et(raw: RawV6RefEt, m: usize) -> Result<V6RefEt, String> {
    let prefix = "v6_portable.ref_et";
    let mu_c = unpack_f64_exact(&format!("{prefix}.mu_c"), &raw.mu_c, REF_ET_C_DIM)?;
    let sc_c = unpack_f64_exact(&format!("{prefix}.sc_c"), &raw.sc_c, REF_ET_C_DIM)?;
    check_nonzero_scale(&format!("{prefix}.sc_c"), &sc_c)?;
    let mu_g = unpack_f64_exact(&format!("{prefix}.mu_g"), &raw.mu_g, REF_ET_G_DIM)?;
    let sc_g = unpack_f64_exact(&format!("{prefix}.sc_g"), &raw.sc_g, REF_ET_G_DIM)?;
    check_nonzero_scale(&format!("{prefix}.sc_g"), &sc_g)?;

    let mut pairs = Vec::with_capacity(raw.pairs.len());
    for (idx, p) in raw.pairs.into_iter().enumerate() {
        let pp = format!("{prefix}.pairs[{idx}]");
        if p.a >= m || p.b >= m || p.a == p.b {
            return Err(format!("{pp} 模型索引越界"));
        }
        if !p.emid.is_finite() || !p.rel.is_finite() {
            return Err(format!("{pp} 非有限标量"));
        }
        let w1 = unpack_f64_exact(&format!("{pp}.w1"), &p.w1, REF_ET_W1_DIM)?;
        let m1 = unpack_f64_exact(&format!("{pp}.m1"), &p.m1, REF_ET_W1_DIM)?;
        let w2 = unpack_f64_exact(&format!("{pp}.w2"), &p.w2, REF_ET_W2_DIM)?;
        let m2 = unpack_f64_exact(&format!("{pp}.m2"), &p.m2, REF_ET_W2_DIM)?;
        let mu_a = unpack_f64_exact(&format!("{pp}.mu_a"), &p.mu_a, 2)?;
        let mu_b = unpack_f64_exact(&format!("{pp}.mu_b"), &p.mu_b, 2)?;
        let var2 = unpack_f64_exact(&format!("{pp}.var2"), &p.var2, 2)?;
        if var2[0] <= 0.0 || var2[1] <= 0.0 {
            return Err(format!("{pp}.var2 必须为正"));
        }
        let w_map = build_sparse_map(&pp, &p.wi, &p.wv)?;
        pairs.push(V6RefEtPair {
            a: p.a,
            b: p.b,
            w1,
            m1,
            w_map,
            emid: p.emid,
            w2,
            m2,
            mu_a,
            mu_b,
            var2,
            rel: p.rel,
        });
    }

    Ok(V6RefEt {
        mu_c,
        sc_c,
        mu_g,
        sc_g,
        pairs,
    })
}

fn decode_sref_b4(raw: RawV6SrefB4, m: usize) -> Result<V6SrefB4, String> {
    let prefix = "v6_portable.sref_b4";
    let mut scalers = Vec::with_capacity(raw.scalers.len());
    for (idx, s) in raw.scalers.into_iter().enumerate() {
        let sp = format!("{prefix}.scalers[{idx}]");
        let mu = unpack_f64(&format!("{sp}.mu"), &s.mu)?;
        let sc = unpack_f64_exact(&format!("{sp}.sc"), &s.sc, mu.len())?;
        check_nonzero_scale(&format!("{sp}.sc"), &sc)?;
        let (rc, uc, dmps) = if let Some(rc) = s.rc {
            if rc > 0 {
                let uc = unpack_f64_exact(&format!("{sp}.uc"), &s.uc, rc * mu.len())?;
                let dmps = unpack_f64_exact(&format!("{sp}.dmp"), &s.dmp, rc)?;
                (rc, uc, dmps)
            } else {
                (0, Vec::new(), Vec::new())
            }
        } else {
            let dmp_val = s
                .dmp
                .as_f64()
                .ok_or_else(|| format!("{sp}.dmp 缺少 rc 且不是数字"))?;
            if !dmp_val.is_finite() {
                return Err(format!("{sp}.dmp 非有限数"));
            }
            if dmp_val > 0.0 {
                let uc = unpack_f64_exact(&format!("{sp}.uc"), &s.uc, mu.len())?;
                (1, uc, vec![dmp_val])
            } else {
                (0, Vec::new(), Vec::new())
            }
        };
        scalers.push(V6SrefScaler {
            mu,
            sc,
            uc,
            dmps,
            rc,
        });
    }

    if !raw.pairs.is_empty() {
        validate_sref_block_dims(&scalers)?;
    }

    let mut pairs = Vec::with_capacity(raw.pairs.len());
    for (idx, p) in raw.pairs.into_iter().enumerate() {
        let pp = format!("{prefix}.pairs[{idx}]");
        if p.a >= m || p.b >= m || p.a == p.b {
            return Err(format!("{pp} 模型索引越界"));
        }
        if !p.emid_s.is_finite() || !p.bias.is_finite() || !p.rel.is_finite() {
            return Err(format!("{pp} 非有限标量"));
        }
        if p.ws.len() != scalers.len() || p.mids.len() != scalers.len() {
            return Err(format!("{pp} ws/mids 块数与 scalers 不匹配"));
        }
        let mut ws = Vec::with_capacity(scalers.len());
        let mut mids = Vec::with_capacity(scalers.len());
        for (bi, scaler) in scalers.iter().enumerate() {
            let expected = scaler.mu.len();
            ws.push(unpack_f64_exact(
                &format!("{pp}.ws[{bi}]"),
                &p.ws[bi],
                expected,
            )?);
            mids.push(unpack_f64_exact(
                &format!("{pp}.mids[{bi}]"),
                &p.mids[bi],
                expected,
            )?);
        }
        let w_map = build_sparse_map(&pp, &p.wi, &p.wv)?;
        pairs.push(V6SrefPair {
            a: p.a,
            b: p.b,
            ws,
            mids,
            w_map,
            emid_s: p.emid_s,
            bias: p.bias,
            rel: p.rel,
        });
    }

    Ok(V6SrefB4 { scalers, pairs })
}

fn validate_sref_block_dims(scalers: &[V6SrefScaler]) -> Result<(), String> {
    let expected: &[usize] = match scalers.len() {
        6 if scalers[0].mu.len() == 96 => &[96, 162, 1142, 1869, 323, 1401],
        6 => &[225, 658, 1869, 1065, 323, 1401],
        5 => &[96, 225, 727, 1065, 2105],
        4 if scalers[0].mu.len() == 96 => &[96, 162, 1142, 1869],
        4 => &[225, 975, 1869, 1065],
        n => {
            return Err(format!(
                "v6_portable.sref_b4.scalers 数量 {n} 不在支持范围（4/5/6）"
            ));
        }
    };
    for (i, (&want, scaler)) in expected.iter().zip(scalers).enumerate() {
        if scaler.mu.len() != want {
            return Err(format!(
                "v6_portable.sref_b4.scalers[{i}] 维度为 {}，应为 {want}",
                scaler.mu.len()
            ));
        }
    }
    Ok(())
}

fn build_sparse_map(
    prefix: &str,
    wi_raw: &str,
    wv_raw: &Value,
) -> Result<HashMap<i32, f64>, String> {
    let wi = unpack_i32(&format!("{prefix}.wi"), wi_raw)?;
    let wv = unpack_f64_exact(&format!("{prefix}.wv"), wv_raw, wi.len())?;
    let mut map = HashMap::with_capacity(wi.len());
    for (k, v) in wi.into_iter().zip(wv) {
        map.insert(k, v);
    }
    Ok(map)
}

fn check_nonzero_scale(name: &str, values: &[f64]) -> Result<(), String> {
    if values.contains(&0.0) {
        return Err(format!("{name} 含 0"));
    }
    Ok(())
}

fn check_finite_slice(name: &str, values: &[f64]) -> Result<(), String> {
    if values.iter().any(|v| !v.is_finite()) {
        return Err(format!("{name} 含非有限浮点"));
    }
    Ok(())
}

fn check_matrix(
    name: &str,
    matrix: &[Vec<f64>],
    rows: Option<usize>,
    width: usize,
) -> Result<(), String> {
    if let Some(rows) = rows
        && matrix.len() != rows
    {
        return Err(format!("{name} 有 {} 行，应为 {rows}", matrix.len()));
    }
    for (i, row) in matrix.iter().enumerate() {
        if row.len() != width {
            return Err(format!("{name} 第 {i} 行有 {} 项，应为 {width}", row.len()));
        }
    }
    Ok(())
}

fn unpack_f64_exact(name: &str, val: &Value, expected: usize) -> Result<Vec<f64>, String> {
    let out = unpack_f64(name, val)?;
    if out.len() != expected {
        return Err(format!("{name} 有 {} 项，应为 {expected}", out.len()));
    }
    Ok(out)
}

fn unpack_f64(name: &str, val: &Value) -> Result<Vec<f64>, String> {
    let out = match val {
        Value::Object(map) => {
            let b64 = map
                .get("f32")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{name} 缺少 f32 字符串"))?;
            let bytes = decode_base64(name, b64)?;
            if !bytes.len().is_multiple_of(4) {
                return Err(format!("{name} f32 字节数 {} 不是 4 的倍数", bytes.len()));
            }
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f64::from(f32::from_le_bytes(*c)))
                .collect::<Vec<_>>()
        }
        Value::String(b64) => {
            let bytes = decode_base64(name, b64)?;
            if !bytes.len().is_multiple_of(8) {
                return Err(format!("{name} f64 字节数 {} 不是 8 的倍数", bytes.len()));
            }
            bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| f64::from_le_bytes(*c))
                .collect::<Vec<_>>()
        }
        _ => return Err(format!("{name} 必须是 base64 字符串或 {{f32}} 对象")),
    };
    check_finite_slice(name, &out)?;
    Ok(out)
}

fn unpack_i32(name: &str, b64: &str) -> Result<Vec<i32>, String> {
    let bytes = decode_base64(name, b64)?;
    if !bytes.len().is_multiple_of(4) {
        return Err(format!("{name} i32 字节数 {} 不是 4 的倍数", bytes.len()));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| i32::from_le_bytes(*c))
        .collect())
}

fn unpack_mat_i16(name: &str, raw: &RawQuantMat) -> Result<QuantMatrix, String> {
    let [rows, cols] = raw.shape;
    let total = rows
        .checked_mul(cols)
        .ok_or_else(|| format!("{name} shape 溢出"))?;
    let mut data = vec![0.0; total];
    if rows == 0 || cols == 0 {
        return Ok(QuantMatrix { rows, cols, data });
    }
    let s_bytes = decode_base64(&format!("{name}.scales"), &raw.scales)?;
    if s_bytes.len() != rows * 4 {
        return Err(format!(
            "{name}.scales 有 {} 字节，应为 {}",
            s_bytes.len(),
            rows * 4
        ));
    }
    let q_bytes = decode_base64(&format!("{name}.data"), &raw.data)?;
    let bits = raw.bits.unwrap_or(16);
    match bits {
        8 => {
            if q_bytes.len() != total {
                return Err(format!(
                    "{name}.data 有 {} 字节，应为 {total}",
                    q_bytes.len()
                ));
            }
            for r in 0..rows {
                let s_off = r * 4;
                let sc = f64::from(f32::from_le_bytes([
                    s_bytes[s_off],
                    s_bytes[s_off + 1],
                    s_bytes[s_off + 2],
                    s_bytes[s_off + 3],
                ]));
                if !sc.is_finite() {
                    return Err(format!("{name}.scales[{r}] 非有限数"));
                }
                let row_off = r * cols;
                for c in 0..cols {
                    let q = i8::from_le_bytes([q_bytes[row_off + c]]);
                    data[row_off + c] = f64::from(q) * sc;
                }
            }
        }
        16 => {
            let expected = total
                .checked_mul(2)
                .ok_or_else(|| format!("{name}.data 大小溢出"))?;
            if q_bytes.len() != expected {
                return Err(format!(
                    "{name}.data 有 {} 字节，应为 {expected}",
                    q_bytes.len()
                ));
            }
            for r in 0..rows {
                let s_off = r * 4;
                let sc = f64::from(f32::from_le_bytes([
                    s_bytes[s_off],
                    s_bytes[s_off + 1],
                    s_bytes[s_off + 2],
                    s_bytes[s_off + 3],
                ]));
                if !sc.is_finite() {
                    return Err(format!("{name}.scales[{r}] 非有限数"));
                }
                let row_off = r * cols;
                for c in 0..cols {
                    let q_off = (row_off + c) * 2;
                    let q = i16::from_le_bytes([q_bytes[q_off], q_bytes[q_off + 1]]);
                    data[row_off + c] = f64::from(q) * sc;
                }
            }
        }
        other => return Err(format!("{name}.bits={other} 不受支持")),
    }
    Ok(QuantMatrix { rows, cols, data })
}

fn decode_base64(name: &str, input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 == 1 {
        return Err(format!("{name} 的 base64 长度无效"));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4 + 1) * 3);
    let mut buf = 0_u32;
    let mut bits = 0_u8;
    let mut pad_seen = false;
    for (pos, &b) in bytes.iter().enumerate() {
        if b == b'=' {
            pad_seen = true;
            // 填充只能出现在尾部（最多两个 '='）
            if pos + 2 < bytes.len() {
                return Err(format!("{name} 的 base64 填充位置无效"));
            }
            continue;
        }
        if pad_seen {
            return Err(format!("{name} 的 base64 '=' 后出现字符"));
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("{name} 含非法 base64 字符")),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            #[allow(clippy::cast_possible_truncation)]
            out.push((buf >> bits) as u8);
            buf &= (1_u32 << bits) - 1;
        }
    }
    Ok(out)
}
