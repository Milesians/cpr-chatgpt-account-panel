//! ModelTrace v6 概率校准与开放集选择性拒绝评分引擎
//!
//! 严格对应上游 `static/fingerprint-core.js` 第 2665–3542 行。

#![allow(clippy::cast_precision_loss)]

use std::collections::HashSet;

use super::bank::{
    Bank, BankModel, Calibration, PsiSpline, QuantMatrix, V6Bank, V6KrMm, V6Pv, V6Vmf,
};
use super::v6_features::{
    SparseEvents, distinct_order, extract_ar_fisher, extract_chunk_1065, extract_freq_and_replag,
    extract_geometry_fast, extract_markov_1497, extract_model_free, extract_seq_grammar,
    extract_sibling_open, extract_taboo_fast, extract_windowed_cdf_lex_orders,
    precompute_cdf_marg99, score_pl_rank_one_portable,
};
use super::v6_static::{
    ACCEPT_DOM_RIVAL, ACCEPT_DOM_U, ACCEPT_TAU_ABS, ALPHA_SIBLING, GAMMA_COND_VMF, SIBLING_CLIP,
    U_SIBLING_WEIGHT, U_UNIFORM_WEIGHT, VMF_WEIGHTS_6, dot_arr, logaddexp, logaddexp0,
    logsumexp_1d, median_sorted_copy, norm_arr, static_tables, std_arr,
};
use super::{
    Analysis, CalibrationInfo, DIMENSION, Diagnostic, FamilyProbability, ModelResult, family_of,
    first_non_empty, js_similarity,
};

struct PvScores {
    m: Vec<f64>,
    c: Vec<f64>,
}

struct VmfScores {
    coh: Vec<f64>,
    ring: Vec<f64>,
    cent_all: Vec<f64>,
    cent_self: Vec<f64>,
}

struct DecisionInfo {
    decision: String,
    accepted_model: Option<String>,
    reject_reason: Option<String>,
    reject_reason_zh: Option<String>,
    unknown_probability: f64,
    rival_dominance_ratio: f64,
    unknown_dominance_ratio: f64,
}

struct V6ScoreOutput {
    known_probabilities: Vec<f64>,
    conditional_probabilities: Vec<f64>,
    raw_scores: Vec<f64>,
    decision: DecisionInfo,
}

fn eval_psi_spline_scalar(sp: &PsiSpline, x: f64) -> f64 {
    let n = sp.y.len();
    if x >= sp.x_max {
        return sp.y[n - 1] + sp.dy[n - 1] * (x - sp.x_max);
    }
    let xi = if x > 0.0 { x } else { 0.0 };
    let h = sp.x_max / (n - 1) as f64;
    let pos = xi / h;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let k = (pos.floor() as usize).min(n - 2);
    let t = pos - k as f64;
    let t2 = t * t;
    let t3 = t2 * t;
    (2.0 * t3 - 3.0 * t2 + 1.0) * sp.y[k]
        + (t3 - 2.0 * t2 + t) * h * sp.dy[k]
        + (-2.0 * t3 + 3.0 * t2) * sp.y[k + 1]
        + (t3 - t2) * h * sp.dy[k + 1]
}

fn eval_psi_spline_vec(sp: &PsiSpline, xs: &[f64]) -> Vec<f64> {
    xs.iter().map(|&x| eval_psi_spline_scalar(sp, x)).collect()
}

fn mat_vec_mul(mat: &QuantMatrix, vec: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0_f64; mat.rows];
    for (r, out_slot) in out.iter_mut().enumerate() {
        let off = r * mat.cols;
        let mut s = 0.0;
        for (c, &vc) in vec.iter().enumerate() {
            s += mat.data[off + c] * vc;
        }
        *out_slot = s;
    }
    out
}

fn cauchy_radial_row(raw: &[f64], radius: f64) -> Vec<f64> {
    let r_safe = radius.max(1e-6);
    let p = raw.len();
    let mut u = Vec::with_capacity(p);
    let mut sq = 0.0;
    for &v in raw {
        let ui = v / r_safe;
        u.push(ui);
        sq += ui * ui;
    }
    let scale = 1.35 / (1.0 + 0.65 * (sq / p as f64)).sqrt();
    for ui in &mut u {
        *ui *= scale;
    }
    u
}

fn score_pv_one_packet(pv: &V6Pv, rows_x: &[Vec<f64>]) -> PvScores {
    let k_cnt = rows_x.len();
    let dim = pv.mu0.len();
    let p_len = pv.b1.len();
    let mut t1_rows = Vec::with_capacity(k_cnt);
    let mut t3_rows = Vec::with_capacity(k_cnt);

    for x in rows_x {
        let mut z = Vec::with_capacity(dim);
        for (j, &xj) in x.iter().enumerate() {
            z.push((xj - pv.mu0[j]) / pv.sc[j]);
        }
        if pv.damp_c > 0.0 {
            let proj = pv.damp_c * dot_arr(&z, &pv.u_cot);
            for (zj, &uj) in z.iter_mut().zip(&pv.u_cot) {
                *zj -= proj * uj;
            }
        }
        let h1 = mat_vec_mul(&pv.q1, &z);
        let mut raw1 = mat_vec_mul(&pv.w1, &h1);
        for (rp, &bp) in raw1.iter_mut().zip(&pv.b1) {
            *rp += bp;
        }
        let mut raw3 = if pv.shared_q {
            mat_vec_mul(&pv.w3, &h1)
        } else {
            let h3 = mat_vec_mul(&pv.q3, &z);
            mat_vec_mul(&pv.w3, &h3)
        };
        for (rp, &bp) in raw3.iter_mut().zip(&pv.b3) {
            *rp += bp;
        }
        t1_rows.push(cauchy_radial_row(&raw1, pv.r1));
        t3_rows.push(cauchy_radial_row(&raw3, pv.r3));
    }

    let mut m_out = vec![0.0_f64; p_len];
    let mut c_out = vec![0.0_f64; p_len];
    if k_cnt == 1 {
        for p in 0..p_len {
            let tb = 0.72 * t1_rows[0][p] + 0.28 * t3_rows[0][p];
            m_out[p] = tb;
            c_out[p] = tb.tanh();
        }
        return PvScores { m: m_out, c: c_out };
    }
    if k_cnt == 2 {
        for p in 0..p_len {
            let tb0 = 0.50 * t1_rows[0][p] + 0.50 * t3_rows[0][p];
            let tb1 = 0.50 * t1_rows[1][p] + 0.50 * t3_rows[1][p];
            m_out[p] = 0.5 * (tb0 + tb1);
            let th0 = tb0.tanh();
            let th1 = tb1.tanh();
            let m_th = 0.5 * (th0 + th1);
            let v_th = 0.5 * ((th0 - m_th).powi(2) + (th1 - m_th).powi(2));
            c_out[p] = m_th * (1.0 - 0.60 * v_th).max(0.25);
        }
        return PvScores { m: m_out, c: c_out };
    }

    let mut col_buf = vec![0.0_f64; k_cnt];
    let mut th_buf = vec![0.0_f64; k_cnt];
    let k_f = k_cnt as f64;
    for p in 0..p_len {
        let (mut sum_tb, mut sum_th) = (0.0, 0.0);
        for k in 0..k_cnt {
            let tb = 0.30 * t1_rows[k][p] + 0.70 * t3_rows[k][p];
            col_buf[k] = tb;
            sum_tb += tb;
            let th = tb.tanh();
            th_buf[k] = th;
            sum_th += th;
        }
        col_buf.sort_by(f64::total_cmp);
        let mid = k_cnt >> 1;
        let med = if (k_cnt & 1) == 1 {
            col_buf[mid]
        } else {
            0.5 * (col_buf[mid - 1] + col_buf[mid])
        };
        m_out[p] = 0.65 * (sum_tb / k_f) + 0.35 * med;
        let m_th = sum_th / k_f;
        let mut v_th = 0.0;
        for &th in &th_buf {
            v_th += (th - m_th).powi(2);
        }
        v_th /= k_f;
        c_out[p] = m_th * (1.0 - 0.85 * v_th).max(0.25);
    }
    PvScores { m: m_out, c: c_out }
}

fn score_vmf_one_packet(vm: &V6Vmf, sp: &PsiSpline, rows_x: &[Vec<f64>]) -> VmfScores {
    let k_cnt = rows_x.len();
    let k_f = k_cnt as f64;
    let r = vm.r;
    let m = vm.kappa_c.len();
    let med_kc = median_sorted_copy(&vm.kappa_c);
    let mut kap_u0 = Vec::with_capacity(m);
    let mut rho_ring = Vec::with_capacity(m);
    for c in 0..m {
        kap_u0.push(vm.kappa_c[c].min(med_kc * 1.25));
        rho_ring.push(vm.rho_sib[c].min(0.52 * vm.rho_c[c]));
    }

    let pb0 = eval_psi_spline_vec(sp, &vm.rho_c);
    let ps0 = eval_psi_spline_vec(sp, &vm.rho_sib);
    let pr0 = eval_psi_spline_vec(sp, &rho_ring);
    let log_norm_c = eval_psi_spline_vec(sp, &vm.kappa_c);
    let log_norm_u0 = eval_psi_spline_vec(sp, &kap_u0);

    let dim = vm.mu0.len();
    let mut su = vec![0.0_f64; r];
    let mut zbar = vec![0.0_f64; r];
    for x in rows_x {
        let mut z = Vec::with_capacity(dim);
        for (j, &xj) in x.iter().enumerate() {
            z.push((xj - vm.mu0[j]) / vm.sc[j]);
        }
        let mut zw = mat_vec_mul(&vm.p_proj, &z);
        for (zwj, &oj) in zw.iter_mut().zip(&vm.offset_sub) {
            *zwj -= oj;
        }
        let nrm = norm_arr(&zw).max(1e-12);
        for j in 0..r {
            su[j] += zw[j] / nrm;
            zbar[j] += zw[j] / k_f;
        }
    }
    let su_norm = norm_arr(&su);

    let mut ll_no_norm = vec![0.0_f64; m];
    let mut llc = vec![0.0_f64; m];
    let mut lls = vec![0.0_f64; m];
    let mut llu0 = vec![0.0_f64; m];
    let mut norm_ring = vec![0.0_f64; m];

    for c in 0..m {
        let mu_off = c * r;
        let kc = vm.kappa_c[c];
        let rc = vm.rho_c[c];
        let rs = vm.rho_sib[c];
        let rr = rho_ring[c];
        let (mut nb2, mut ns2, mut nr2) = (0.0, 0.0, 0.0);
        for (j, &suj) in su.iter().enumerate() {
            let m_j = vm.m_unit_base[mu_off + j];
            let uq = kc * suj;
            let vb = m_j * rc + uq;
            let vs = m_j * rs + uq;
            let vr = m_j * rr + uq;
            nb2 += vb * vb;
            ns2 += vs * vs;
            nr2 += vr * vr;
        }
        let lnn = eval_psi_spline_scalar(sp, nb2.sqrt()) - pb0[c];
        ll_no_norm[c] = lnn;
        llc[c] = -k_f * log_norm_c[c] + lnn;
        lls[c] = -k_f * log_norm_c[c] + eval_psi_spline_scalar(sp, ns2.sqrt()) - ps0[c];
        llu0[c] = -k_f * log_norm_u0[c] + eval_psi_spline_scalar(sp, su_norm * kap_u0[c]);
        norm_ring[c] = nr2.sqrt();
    }

    let llu = logaddexp(
        (U_UNIFORM_WEIGHT / m as f64).ln() + logsumexp_1d(&llu0),
        (U_SIBLING_WEIGHT / m as f64).ln() + logsumexp_1d(&lls),
    );
    let mut coh = Vec::with_capacity(m);
    let mut ring = Vec::with_capacity(m);
    for c in 0..m {
        coh.push(llc[c] - llu);
        let ll_unif_r = eval_psi_spline_scalar(sp, su_norm * vm.kappa_c[c]);
        let ll_halo_r = eval_psi_spline_scalar(sp, norm_ring[c]) - pr0[c];
        ring.push(ll_no_norm[c] - logaddexp(0.28_f64.ln() + ll_unif_r, 0.72_f64.ln() + ll_halo_r));
    }

    let zb_norm = norm_arr(&zbar).max(1e-12);
    let ubar: Vec<f64> = zbar.iter().map(|&v| v / zb_norm).collect();

    let est = &vm.open_est;
    let (kap_o_buf, kh_o_buf, ln_o_buf, lnh_o_buf);
    let (kap_o, ln_o, kh_o, lnh_o): (&[f64], &[f64], &[f64], &[f64]) = if k_cnt >= 3 {
        (&est.kap3, &est.ln3, &est.kh3, &est.lnh3)
    } else if k_cnt == 2 {
        kap_o_buf = (0..m)
            .map(|c| 0.5 * (est.kap1[c] + est.kap3[c]))
            .collect::<Vec<_>>();
        kh_o_buf = (0..m)
            .map(|c| 0.5 * (est.kh1[c] + est.kh3[c]))
            .collect::<Vec<_>>();
        ln_o_buf = eval_psi_spline_vec(sp, &kap_o_buf);
        lnh_o_buf = eval_psi_spline_vec(sp, &kh_o_buf);
        (&kap_o_buf, &ln_o_buf, &kh_o_buf, &lnh_o_buf)
    } else {
        (&est.kap1, &est.ln1, &est.kh1, &est.lnh1)
    };

    let mut ll_co = Vec::with_capacity(m);
    let mut ll_ho = Vec::with_capacity(m);
    for c in 0..m {
        let mu_off = c * r;
        let mut cos_v = 0.0;
        for (j, &uj) in ubar.iter().enumerate() {
            cos_v += vm.m_unit_base[mu_off + j] * uj;
        }
        ll_co.push(kap_o[c] * cos_v - ln_o[c]);
        ll_ho.push(kh_o[c] * cos_v - lnh_o[c]);
    }
    let a_m = 0.30_f64.ln();
    let ll_u_mix = logaddexp(a_m, (0.70 / m as f64).ln() + logsumexp_1d(&ll_ho));
    let mut cent_all = Vec::with_capacity(m);
    let mut cent_self = Vec::with_capacity(m);
    for c in 0..m {
        cent_all.push(ll_co[c] - ll_u_mix);
        cent_self.push(ll_co[c] - logaddexp(a_m, 0.70_f64.ln() + ll_ho[c]));
    }

    VmfScores {
        coh,
        ring,
        cent_all,
        cent_self,
    }
}

fn score_krr_one_packet(kr: &V6KrMm, rows_x: &[Vec<f64>], m: usize) -> Vec<f64> {
    let k_cnt = rows_x.len();
    let k_f = k_cnt as f64;
    let dim = kr.mu.len();
    let n_lm = kr.n_lm;
    let d_sub = kr.p_krr.rows;
    let mut out = vec![0.0_f64; m];

    let mut lm_n2 = Vec::with_capacity(n_lm);
    for l in 0..n_lm {
        let off = l * d_sub;
        let mut s = 0.0;
        for j in 0..d_sub {
            let v = kr.z_lm.data[off + j];
            s += v * v;
        }
        lm_n2.push(s);
    }

    for x in rows_x {
        let mut z = Vec::with_capacity(dim);
        for (j, &xj) in x.iter().enumerate() {
            z.push((xj - kr.mu[j]) / kr.sd[j]);
        }
        let zq = mat_vec_mul(&kr.p_krr, &z);
        let q_n2 = dot_arr(&zq, &zq);

        let mut k_rbf = Vec::with_capacity(n_lm);
        let mut k_lap = Vec::with_capacity(n_lm);
        for (l, &lmn2) in lm_n2.iter().enumerate() {
            let off = l * d_sub;
            let mut dot_l = 0.0;
            for (j, &zqj) in zq.iter().enumerate() {
                dot_l += zqj * kr.z_lm.data[off + j];
            }
            let d2 = (q_n2 + lmn2 - 2.0 * dot_l).max(0.0);
            let scaled = d2 / kr.bw;
            k_rbf.push((-scaled).exp());
            k_lap.push((-scaled.sqrt()).exp());
        }

        let (mut ex_rbf, mut ex_lap) = (0.0, 0.0);
        for i in 0..n_lm {
            let r_off = i * n_lm;
            let (mut hr, mut hl) = (0.0, 0.0);
            for j in 0..n_lm {
                hr += k_rbf[j] * kr.h_rbf.data[r_off + j];
                hl += k_lap[j] * kr.h_lap.data[r_off + j];
            }
            ex_rbf += k_rbf[i] * hr;
            ex_lap += k_lap[i] * hl;
        }
        let den_rbf = ((1.0 - ex_rbf).max(0.0) + 0.08).sqrt();
        let den_lap = ((1.0 - ex_lap).max(0.0) + 0.08).sqrt();

        for (c, slot) in out.iter_mut().enumerate() {
            let (mut f_rbf, mut f_lap) = (0.0, 0.0);
            for l in 0..n_lm {
                let a_off = l * m + c;
                f_rbf += k_rbf[l] * kr.alpha_rbf[a_off];
                f_lap += k_lap[l] * kr.alpha_lap[a_off];
            }
            *slot += (0.45 * (f_rbf / den_rbf) + 0.55 * (f_lap / den_lap)) / k_f;
        }
    }
    out
}

fn evaluate_selective_decision(
    known_probs: &[f64],
    p_u: f64,
    present_sources: &[String],
) -> DecisionInfo {
    let m = present_sources.len();
    let mut top_idx = 0;
    for i in 1..m {
        if known_probs[i] > known_probs[top_idx] {
            top_idx = i;
        }
    }
    let p1 = known_probs[top_idx];
    let mut p2 = 0.0;
    let mut runner_label: Option<&str> = None;
    if m >= 2 {
        let mut runner_idx = None;
        for i in 0..m {
            if i != top_idx && runner_idx.is_none_or(|ri| known_probs[i] > known_probs[ri]) {
                runner_idx = Some(i);
            }
        }
        if let Some(ri) = runner_idx {
            p2 = known_probs[ri];
            runner_label = Some(present_sources[ri].as_str());
        }
    }

    let rival_ratio = p1 / p2.max(1e-12);
    let u_ratio = p1 / p_u.max(1e-12);

    if p1 >= ACCEPT_TAU_ABS && rival_ratio >= ACCEPT_DOM_RIVAL && u_ratio >= ACCEPT_DOM_U {
        DecisionInfo {
            decision: "accept".to_owned(),
            accepted_model: Some(present_sources[top_idx].clone()),
            reject_reason: None,
            reject_reason_zh: None,
            unknown_probability: p_u,
            rival_dominance_ratio: rival_ratio,
            unknown_dominance_ratio: u_ratio,
        }
    } else {
        let (reason, reason_zh) = if u_ratio < ACCEPT_DOM_U {
            (
                "outside_library_or_incompatible",
                format!(
                    "未知/库外来源概率过高（P(U) = {:.1}%，Top-1 / U = {:.2}× < {:.1}×），疑似未收录型号或受强系统提示词干扰",
                    p_u * 100.0,
                    u_ratio,
                    ACCEPT_DOM_U
                ),
            )
        } else if rival_ratio < ACCEPT_DOM_RIVAL {
            let runner = runner_label.unwrap_or("unknown");
            (
                "insufficient_margin_over_rival",
                format!(
                    "候选近亲区分度不足（领先次优 {runner} 仅 {:.2}× < {:.1}×），建议提供完整 3 条挑战回答",
                    rival_ratio, ACCEPT_DOM_RIVAL
                ),
            )
        } else {
            (
                "below_absolute_probability_floor",
                format!(
                    "最高候选绝对概率不足（P_abs = {:.1}% < {:.0}%）",
                    p1 * 100.0,
                    ACCEPT_TAU_ABS * 100.0
                ),
            )
        };
        DecisionInfo {
            decision: "reject".to_owned(),
            accepted_model: None,
            reject_reason: Some(reason.to_owned()),
            reject_reason_zh: Some(reason_zh),
            unknown_probability: p_u,
            rival_dominance_ratio: rival_ratio,
            unknown_dominance_ratio: u_ratio,
        }
    }
}

fn concat_slices(slices: &[&[f64]]) -> Vec<f64> {
    let total: usize = slices.iter().map(|s| s.len()).sum();
    let mut out = Vec::with_capacity(total);
    for s in slices {
        out.extend_from_slice(s);
    }
    out
}

fn take_cols(vec: &[f64], cols: &[usize]) -> Vec<f64> {
    cols.iter().map(|&c| vec[c]).collect()
}

fn sparse_dot(ets: &[SparseEvents], w_map: &std::collections::HashMap<i32, f64>) -> f64 {
    if w_map.is_empty() {
        return 0.0;
    }
    let mut et_sum = 0.0;
    for et in ets {
        for (&idx, &val) in et.idx.iter().zip(&et.val) {
            if let Some(&wv) = w_map.get(&idx) {
                et_sum += val * wv;
            }
        }
    }
    et_sum / ets.len() as f64
}

fn score_v6_portable_packet(sequences: &[Vec<usize>], decoded: &V6Bank) -> V6ScoreOutput {
    let st = static_tables();
    let mut canon_members: Vec<Vec<usize>> = sequences.to_vec();
    canon_members.sort();
    let k_cnt = canon_members.len();
    let k_f = k_cnt as f64;
    let m = decoded.m;
    let m_base = decoded.ar_m_base();

    let n_sb4_scalers = decoded.sref_b4.scalers.len();
    let has_pairs = !decoded.sref_b4.pairs.is_empty();
    let has_b5 = has_pairs && n_sb4_scalers == 5;
    let has_b6 = has_pairs && n_sb4_scalers == 6;

    let mut v1s = Vec::with_capacity(k_cnt);
    let mut v2s = Vec::with_capacity(k_cnt);
    let mut v3s = Vec::with_capacity(k_cnt);
    let mut v4s = Vec::with_capacity(k_cnt);
    let mut v5s = Vec::with_capacity(k_cnt);
    let mut krrs = Vec::with_capacity(k_cnt);
    let mut m14fs = Vec::with_capacity(k_cnt);

    let mut cdfs = Vec::with_capacity(k_cnt);
    let mut cdf_stables = Vec::with_capacity(k_cnt);
    let mut lexs = Vec::with_capacity(k_cnt);
    let mut dgs = Vec::with_capacity(k_cnt);
    let mut fulls = Vec::with_capacity(k_cnt);
    let mut vms = Vec::with_capacity(k_cnt);
    let mut geoms = Vec::with_capacity(k_cnt);
    let mut ets = Vec::with_capacity(k_cnt);
    let mut opens = Vec::with_capacity(if has_b5 { k_cnt } else { 0 });
    let mut hg6s = Vec::with_capacity(if has_b6 { k_cnt } else { 0 });
    let mut taboos = Vec::with_capacity(if has_b6 { k_cnt } else { 0 });
    let mut grams = Vec::with_capacity(if has_b6 { k_cnt } else { 0 });

    let mut pl_sum = vec![0.0_f64; m];
    let mut pl_pop_sum = 0.0;

    for arr in &canon_members {
        let ord_a = distinct_order(arr);
        let mf = extract_model_free(arr);
        let f_freq = extract_freq_and_replag(arr);
        let f_geom = extract_geometry_fast(arr);
        let marg99 = precompute_cdf_marg99(arr);
        let f1497 = extract_markov_1497(arr);
        let f_chunk = extract_chunk_1065(arr);
        let f_ar = extract_ar_fisher(arr, &decoded.ar_b0, &decoded.ar_a0, m_base);
        let win = extract_windowed_cdf_lex_orders(arr, &ord_a, &marg99, &decoded.hazard);

        let inv_ow = 1.0 / win.orders.len() as f64;
        for ord_w in &win.orders {
            let (cls, pop) =
                score_pl_rank_one_portable(&decoded.rv_coefs, m, &decoded.rv_shared, ord_w);
            for c in 0..m {
                pl_sum[c] += cls[c] * inv_ow;
            }
            pl_pop_sum += pop * inv_ow;
        }

        let fc = win.cdf;
        let fl = win.lex;

        v1s.push(fc[..195].to_vec());
        v2s.push(concat_slices(&[&fl, &fc[96..195], &f_freq]));
        v4s.push(concat_slices(&[&f1497, &f_chunk]));
        v5s.push(concat_slices(&[&fc, &mf.f_dyn, &f_geom, &mf.f_pl]));
        krrs.push(concat_slices(&[&f_ar[..1088], &f1497, &fc, &f_geom]));
        m14fs.push(concat_slices(&[&f1497, &f_freq]));
        v3s.push(f_ar);

        cdf_stables.push(take_cols(&fc, &st.stable_cdf_cols));
        dgs.push(concat_slices(&[&mf.f_dyn, &f_geom]));
        fulls.push(concat_slices(&[&fc, &mf.f_pl, &mf.fh]));
        vms.push(concat_slices(&[&f1497, &f_chunk[355..]]));
        if has_b5 {
            opens.push(extract_sibling_open(arr, &decoded.hazard));
        }
        if has_b6 {
            hg6s.push(concat_slices(&[&mf.fh, &f_geom]));
            taboos.push(extract_taboo_fast(arr));
            grams.push(extract_seq_grammar(arr));
        }
        cdfs.push(fc);
        lexs.push(fl);
        geoms.push(f_geom);
        ets.push(mf.fet);
    }

    let pl_gain: Vec<f64> = pl_sum.iter().map(|&s| s - pl_pop_sum).collect();

    let p_count = (m * (m - 1)) / 2;
    let mut p_first = Vec::with_capacity(p_count);
    let mut p_second = Vec::with_capacity(p_count);
    for a in 0..m {
        for b in a + 1..m {
            p_first.push(a);
            p_second.push(b);
        }
    }

    let pv_out1 = score_pv_one_packet(&decoded.pvs[0], &v1s);
    let pv_out2 = score_pv_one_packet(&decoded.pvs[1], &v2s);
    let pv_out3 = score_pv_one_packet(&decoded.pvs[2], &v3s);
    let pv_out4 = score_pv_one_packet(&decoded.pvs[3], &v4s);
    let pv_out5 = score_pv_one_packet(&decoded.pvs[4], &v5s);

    let kr_s = score_krr_one_packet(&decoded.kr_mm, &krrs, m);
    let med_kr = median_sorted_copy(&kr_s);
    let std_kr = std_arr(&kr_s).max(0.12);
    let kr_z: Vec<f64> = kr_s.iter().map(|&v| (v - med_kr) / std_kr).collect();

    let v_inputs: [&[Vec<f64>]; 6] = [&v3s, &cdf_stables, &dgs, &fulls, &lexs, &vms];
    let mut coh_tot = vec![0.0_f64; m];
    let mut rng_tot = vec![0.0_f64; m];
    let mut cent_all = vec![0.0_f64; m];
    let mut cent_self = vec![0.0_f64; m];
    for ch in 0..6 {
        let w_v = VMF_WEIGHTS_6[ch];
        let vm = &decoded.vmfs[ch];
        let sp = &decoded.psi_splines[&vm.r];
        let v_res = score_vmf_one_packet(vm, sp, v_inputs[ch]);
        for c in 0..m {
            coh_tot[c] += w_v * v_res.coh[c];
            rng_tot[c] += w_v * v_res.ring[c];
            cent_all[c] += w_v * v_res.cent_all[c];
            cent_self[c] += w_v * v_res.cent_self[c];
        }
    }

    let b4_covered: HashSet<(usize, usize)> = decoded
        .sref_b4
        .pairs
        .iter()
        .map(|pm| (pm.a, pm.b))
        .collect();
    let r_vmf0: Vec<f64> = coh_tot.iter().map(|&c| GAMMA_COND_VMF * c).collect();
    let mut r_vmf = r_vmf0.clone();

    if !decoded.ref_et.pairs.is_empty() {
        let lse_r = logsumexp_1d(&r_vmf0);
        let q0: Vec<f64> = r_vmf0.iter().map(|&v| (v - lse_r).exp()).collect();

        let mut zc = vec![0.0_f64; 225];
        for j in 0..225 {
            let mut s = 0.0;
            for cdf in &cdfs {
                s += (cdf[j] - decoded.ref_et.mu_c[j]) / decoded.ref_et.sc_c[j];
            }
            zc[j] = s / k_f;
        }
        let g_dim = decoded.ref_et.mu_g.len();
        let mut zg = vec![0.0_f64; g_dim];
        for j in 0..g_dim {
            let mut s = 0.0;
            for geom in &geoms {
                s += (geom[j] - decoded.ref_et.mu_g[j]) / decoded.ref_et.sc_g[j];
            }
            zg[j] = s / k_f;
        }
        let z_sub = take_cols(&zc, &st.subliminal_cols);
        let z_mg = concat_slices(&[&take_cols(&zc, &st.macro_cols), &zg]);
        let mut adj = vec![0.0_f64; m];

        for pm in &decoded.ref_et.pairs {
            let (a, b) = (pm.a, pm.b);
            if b4_covered.contains(&(a, b)) || q0[a] + q0[b] < 0.01 {
                continue;
            }
            let et_sc = sparse_dot(&ets, &pm.w_map) - pm.emid;
            let mut dot1 = 0.0;
            for (j, &zv) in z_sub.iter().enumerate() {
                dot1 += (zv - pm.m1[j]) * pm.w1[j];
            }
            let s1 = 0.55 * dot1 + 0.45 * et_sc;
            let mut s2 = 0.0;
            for (j, &zv) in z_mg.iter().enumerate() {
                s2 += (zv - pm.m2[j]) * pm.w2[j];
            }

            let v0 = pm.var2[0] / k_f;
            let v1 = pm.var2[1] / k_f;
            let lla = -0.5 * (((s1 - pm.mu_a[0]).powi(2)) / v0 + ((s2 - pm.mu_a[1]).powi(2)) / v1);
            let llb = -0.5 * (((s1 - pm.mu_b[0]).powi(2)) / v0 + ((s2 - pm.mu_b[1]).powi(2)) / v1);
            let lam_ab = (ALPHA_SIBLING * pm.rel * (lla - llb)).clamp(-SIBLING_CLIP, SIBLING_CLIP);
            adj[a] += q0[b] * lam_ab;
            adj[b] -= q0[a] * lam_ab;
        }
        for c in 0..m {
            r_vmf[c] = r_vmf0[c] + adj[c];
        }
    }

    let mut b4_pair_mat = vec![0.0_f64; m * m];
    if !decoded.sref_b4.pairs.is_empty() {
        let k_gain = k_f / (1.0 + (k_cnt - 1) as f64 * 0.12);
        let cdfs96: Vec<Vec<f64>> = cdfs.iter().map(|fc| fc[..96].to_vec()).collect();
        let m14f_tail: Vec<Vec<f64>> = m14fs.iter().map(|mf| mf[355..1497].to_vec()).collect();
        let m14f_split: Vec<Vec<f64>> = m14fs
            .iter()
            .map(|mf| concat_slices(&[&mf[..355], &mf[1497..]]))
            .collect();

        let raw_blocks: Vec<&[Vec<f64>]> = if has_b6 && decoded.sref_b4.scalers[0].mu.len() == 96 {
            vec![&cdfs96, &cdf_stables, &m14f_tail, &m14fs, &taboos, &grams]
        } else if has_b6 {
            vec![&cdfs, &hg6s, &m14fs, &lexs, &taboos, &grams]
        } else if n_sb4_scalers == 4 && decoded.sref_b4.scalers[0].mu.len() == 96 {
            vec![&cdfs96, &cdf_stables, &m14f_tail, &m14fs]
        } else if has_b5 {
            vec![&cdfs96, &cdfs, &m14f_split, &lexs, &opens]
        } else {
            vec![&cdfs, &dgs, &m14fs, &lexs]
        };

        let mut z_bars = Vec::with_capacity(raw_blocks.len());
        for (bi, blk_rows) in raw_blocks.iter().enumerate() {
            let scaler = &decoded.sref_b4.scalers[bi];
            let db = scaler.mu.len();
            let mut zb_mean = vec![0.0_f64; db];
            let mut projs = vec![0.0_f64; scaler.rc];
            for row in *blk_rows {
                let mut z = Vec::with_capacity(db);
                for (j, &rv) in row.iter().enumerate() {
                    z.push((rv - scaler.mu[j]) / scaler.sc[j]);
                }
                if scaler.rc > 0 {
                    for (r, proj_slot) in projs.iter_mut().enumerate() {
                        let off = r * db;
                        let mut s = 0.0;
                        for (j, &zj) in z.iter().enumerate() {
                            s += zj * scaler.uc[off + j];
                        }
                        *proj_slot = scaler.dmps[r] * s;
                    }
                    for (r, &p) in projs.iter().enumerate() {
                        let off = r * db;
                        for (j, zj) in z.iter_mut().enumerate() {
                            *zj -= p * scaler.uc[off + j];
                        }
                    }
                }
                for j in 0..db {
                    zb_mean[j] += z[j] / k_f;
                }
            }
            z_bars.push(zb_mean);
        }

        for pm in &decoded.sref_b4.pairs {
            let et_sc = if pm.w_map.is_empty() {
                0.0
            } else {
                sparse_dot(&ets, &pm.w_map) - pm.emid_s
            };
            let mut tot1 = et_sc + pm.bias;
            for (bi, zb) in z_bars.iter().enumerate() {
                let mid = &pm.mids[bi];
                let w = &pm.ws[bi];
                for j in 0..zb.len() {
                    tot1 += (zb[j] - mid[j]) * w[j];
                }
            }
            let llr_k = (pm.rel * k_gain * tot1).clamp(-9.5, 9.5);
            b4_pair_mat[pm.a * m + pm.b] = llr_k;
            b4_pair_mat[pm.b * m + pm.a] = -llr_k;
        }
    }

    let th_use_buf: Vec<f64>;
    let (th_use, tau_use): (&[f64], f64) = if k_cnt >= 3 {
        (&decoded.theta_3, decoded.tau_3)
    } else if k_cnt == 2 {
        th_use_buf = (0..13)
            .map(|j| 0.45 * decoded.theta_1[j] + 0.55 * decoded.theta_3[j])
            .collect();
        (&th_use_buf, decoded.tau_2)
    } else {
        (&decoded.theta_1, decoded.tau_1)
    };

    let mut l_mat = vec![0.0_f64; m * m];
    for p in 0..p_count {
        let a = p_first[p];
        let b = p_second[p];
        let logit = pv_out1.m[p] * th_use[0]
            + pv_out1.c[p] * th_use[1]
            + pv_out2.m[p] * th_use[2]
            + pv_out2.c[p] * th_use[3]
            + pv_out3.m[p] * th_use[4]
            + pv_out3.c[p] * th_use[5]
            + pv_out4.m[p] * th_use[6]
            + pv_out4.c[p] * th_use[7]
            + pv_out5.m[p] * th_use[8]
            + pv_out5.c[p] * th_use[9]
            + (pl_gain[a] - pl_gain[b]) * th_use[10]
            + (r_vmf[a] - r_vmf[b]) * th_use[11]
            + (kr_z[a] - kr_z[b]) * th_use[12];
        l_mat[a * m + b] = logit;
        l_mat[b * m + a] = -logit;
    }

    for pm in &decoded.sref_b4.pairs {
        let (a, b, rel) = (pm.a, pm.b, pm.rel);
        if rel >= 0.70 {
            let l_debiased = if a < b {
                let p = a * m - (a * (a + 1)) / 2 + (b - a - 1);
                pv_out1.m[p] * th_use[0]
                    + pv_out1.c[p] * th_use[1]
                    + pv_out4.m[p] * th_use[6]
                    + pv_out4.c[p] * th_use[7]
                    + (pl_gain[a] - pl_gain[b]) * th_use[10]
                    + (r_vmf[a] - r_vmf[b]) * th_use[11]
            } else {
                let p = b * m - (b * (b + 1)) / 2 + (a - b - 1);
                -(pv_out1.m[p] * th_use[0]
                    + pv_out1.c[p] * th_use[1]
                    + pv_out4.m[p] * th_use[6]
                    + pv_out4.c[p] * th_use[7]
                    + (pl_gain[b] - pl_gain[a]) * th_use[10]
                    + (r_vmf[b] - r_vmf[a]) * th_use[11])
            };
            let lo_ab = 0.25 * l_debiased + 1.20 * b4_pair_mat[a * m + b];
            l_mat[a * m + b] = lo_ab;
            l_mat[b * m + a] = -lo_ab;
        } else {
            let sib_boost = b4_pair_mat[a * m + b];
            l_mat[a * m + b] += sib_boost;
            l_mat[b * m + a] -= sib_boost;
        }
    }

    let mut scaled_cond = vec![0.0_f64; m];
    let mut neg_row = vec![0.0_f64; m];
    for a in 0..m {
        for b in 0..m {
            neg_row[b] = -l_mat[a * m + b];
        }
        scaled_cond[a] = tau_use * (-logsumexp_1d(&neg_row));
    }
    let lse_cond = logsumexp_1d(&scaled_cond);
    let mut log_q_cond = vec![0.0_f64; m];
    let mut top_idx = 0;
    for c in 0..m {
        log_q_cond[c] = scaled_cond[c] - lse_cond;
        if scaled_cond[c] > scaled_cond[top_idx] {
            top_idx = c;
        }
    }

    let pi_unknown = 0.5_f64;
    let log_prior_odds = ((1.0 - pi_unknown) / pi_unknown).ln();
    let n_top = decoded.vmfs[3].eff_n[top_idx];
    let size_scale = n_top / (n_top + 4.5);

    let lbf_coh = (0.76 * (logsumexp_1d(&coh_tot) - (m as f64).ln())).max(-3.60);
    let (tau_ring, w_krr, krr_flr, cent_thr) = if k_cnt >= 3 {
        (1.06 * size_scale, 2.20, 0.12, 1.48 * size_scale)
    } else if k_cnt == 2 {
        (0.75 * size_scale, 1.75, 0.11, 1.01 * size_scale)
    } else {
        (0.44 * size_scale, 1.30, 0.10, 0.54 * size_scale)
    };

    let lbf_ring = 0.85 * (rng_tot[top_idx] - tau_ring) + w_krr * (kr_s[top_idx] - krr_flr);
    let cent_lse = logsumexp_1d(&cent_all) - (m as f64).ln();
    let lbf_cent = 0.45 * (0.45 * cent_lse + 0.55 * cent_self[top_idx] - cent_thr);
    let lbf_known_total = 0.44 * lbf_coh + 0.44 * lbf_ring + 0.12 * lbf_cent + log_prior_odds;

    let log_p_u = -logaddexp0(lbf_known_total);
    let log_p_known = -logaddexp0(-lbf_known_total);
    let mut joint_lp = Vec::with_capacity(m + 1);
    for &lp in &log_q_cond {
        joint_lp.push(log_p_known + lp);
    }
    joint_lp.push(log_p_u);
    let lse_joint = logsumexp_1d(&joint_lp);
    let mut probs = Vec::with_capacity(m + 1);
    let mut prob_sum = 0.0;
    for &lp in &joint_lp {
        let p = (lp - lse_joint).exp();
        probs.push(p);
        prob_sum += p;
    }
    for p in &mut probs {
        *p /= prob_sum;
    }

    let known_probabilities = probs[..m].to_vec();
    let p_u = probs[m];
    let mut conditional_probabilities: Vec<f64> = log_q_cond.iter().map(|&lp| lp.exp()).collect();
    let cond_sum: f64 = conditional_probabilities.iter().sum();
    for p in &mut conditional_probabilities {
        *p /= cond_sum;
    }

    let decision = evaluate_selective_decision(&known_probabilities, p_u, &decoded.present_sources);
    V6ScoreOutput {
        known_probabilities,
        conditional_probabilities,
        raw_scores: scaled_cond,
        decision,
    }
}

fn family_display_fallback(family: &str, models: &[BankModel]) -> String {
    for model in models {
        if family_of(model) == family && !model.family_name.is_empty() {
            return model.family_name.clone();
        }
    }
    match family {
        "gpt" => "GPT".to_owned(),
        "claude" => "Claude".to_owned(),
        _ => family.to_owned(),
    }
}

pub(super) fn analyze_v6(
    bank: &Bank,
    decoded: &V6Bank,
    valid: &[(Vec<usize>, Vec<f64>)],
    diagnostics: &[Diagnostic],
) -> Analysis {
    let sequences: Vec<Vec<usize>> = valid.iter().map(|(nums, _)| nums.clone()).collect();
    let v6_out = score_v6_portable_packet(&sequences, decoded);

    let mut pooled = vec![0.0_f64; DIMENSION];
    for (i, slot) in pooled.iter_mut().enumerate() {
        for (_, counts) in valid {
            *slot += counts[i];
        }
    }

    let mut family_order: Vec<String> = Vec::new();
    let mut family_names: Vec<String> = Vec::new();
    for model in &bank.models {
        let family = family_of(model);
        if !family_order.iter().any(|f| f == family) {
            family_order.push(family.to_owned());
            family_names.push(family_display_fallback(family, &bank.models));
        }
    }
    let family_name_of = |family: &str| {
        let i = family_order.iter().position(|f| f == family).unwrap_or(0);
        family_names[i].clone()
    };

    let mut results: Vec<ModelResult> = bank
        .models
        .iter()
        .enumerate()
        .map(|(i, model)| {
            let idx = decoded.model_to_src[i];
            let family = family_of(model);
            ModelResult {
                model: model.id.clone(),
                display_name: first_non_empty(&model.display_name, &model.id).to_owned(),
                probability: v6_out.known_probabilities[idx],
                in_library_probability: Some(v6_out.conditional_probabilities[idx]),
                profile_similarity: js_similarity(&pooled, &model.counts),
                score: v6_out.raw_scores[idx],
                family: family.to_owned(),
                family_name: family_name_of(family),
                conditional_probability: 0.0,
            }
        })
        .collect();

    results.sort_by(|a, b| {
        b.probability.total_cmp(&a.probability).then_with(|| {
            b.in_library_probability
                .unwrap_or(0.0)
                .total_cmp(&a.in_library_probability.unwrap_or(0.0))
        })
    });

    let family_probability: Vec<f64> = family_order
        .iter()
        .map(|family| {
            results
                .iter()
                .filter(|r| r.family == *family)
                .map(|r| r.probability)
                .sum()
        })
        .collect();
    for r in &mut results {
        let i = family_order
            .iter()
            .position(|f| f == &r.family)
            .unwrap_or(0);
        let fp = family_probability[i];
        r.conditional_probability = if fp > 0.0 { r.probability / fp } else { 0.0 };
    }

    let mut winning = 0;
    for i in 1..family_order.len() {
        if family_probability[i] > family_probability[winning] {
            winning = i;
        }
    }
    let family_probabilities = family_order
        .iter()
        .enumerate()
        .map(|(i, family)| FamilyProbability {
            family: family.clone(),
            display_name: family_names[i].clone(),
            probability: family_probability[i],
        })
        .collect();

    let key = valid.len().min(3).to_string();
    let calibration = bank.calibration.get(&key).copied().unwrap_or(Calibration {
        beta: 1.0,
        cv_accuracy: 0.0,
    });

    Analysis {
        prediction: results[0].model.clone(),
        prediction_name: results[0].display_name.clone(),
        probability: results[0].probability,
        in_library_probability: results[0].in_library_probability,
        decision: Some(v6_out.decision.decision),
        accepted_model: v6_out.decision.accepted_model,
        reject_reason: v6_out.decision.reject_reason,
        reject_reason_zh: v6_out.decision.reject_reason_zh,
        unknown_probability: Some(v6_out.decision.unknown_probability),
        rival_dominance_ratio: Some(v6_out.decision.rival_dominance_ratio),
        unknown_dominance_ratio: Some(v6_out.decision.unknown_dominance_ratio),
        used_outputs: valid.len(),
        results,
        diagnostics: diagnostics.to_vec(),
        calibration: CalibrationInfo {
            queries: key,
            beta: calibration.beta,
            cv_accuracy: calibration.cv_accuracy,
        },
        family_prediction: family_order[winning].clone(),
        family_prediction_name: family_names[winning].clone(),
        family_probability: family_probability[winning],
        family_probabilities,
    }
}
