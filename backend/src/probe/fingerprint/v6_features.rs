//! ModelTrace v6 特征提取器与 Plackett-Luce 打分
//!
//! 严格对应上游 `static/fingerprint-core.js` 第 531–2480 行。

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::HashMap;

use super::DIMENSION;
use super::v6_static::{
    LAG_BINS_EDGE, RES_SCALES, corrcoef_1d, dot_arr, js_sign, leg_poly_matrix, logaddexp,
    logsumexp_1d, mean_arr, norm_arr, quantile_linear, split_chunks, static_tables, std_arr,
};

pub(super) struct SparseEvents {
    pub(super) idx: Vec<i32>,
    pub(super) val: Vec<f64>,
}

pub(super) struct ModelFreeFeatures {
    pub(super) fh: Vec<f64>,
    pub(super) f_pl: Vec<f64>,
    pub(super) f_dyn: Vec<f64>,
    pub(super) fet: SparseEvents,
}

pub(super) struct WindowedCdfLex {
    pub(super) cdf: Vec<f64>,
    pub(super) lex: Vec<f64>,
    pub(super) orders: Vec<Vec<usize>>,
}

pub(super) fn distinct_order(arr: &[usize]) -> Vec<usize> {
    let mut seen = [false; DIMENSION];
    let mut out = Vec::with_capacity(arr.len().min(DIMENSION));
    for &v in arr {
        if (1..=DIMENSION).contains(&v) {
            let z = v - 1;
            if !seen[z] {
                seen[z] = true;
                out.push(z);
            }
        }
    }
    out
}

pub(super) fn precompute_cdf_marg99(arr: &[usize]) -> Vec<f64> {
    let st = static_tables();
    let len = arr.len();
    let mut out = vec![0.0_f64; 99];
    let mut out_pos = 0;
    let taus = [16.0_f64, 64.0, 1e9];

    for &tau in &taus {
        let mut w = vec![0.0_f64; len];
        let mut ws = 0.0;
        for (i, wi_slot) in w.iter_mut().enumerate() {
            let wi = (-(i as f64) / tau).exp();
            *wi_slot = wi;
            ws += wi;
        }
        if ws > 0.0 {
            for wi in &mut w {
                *wi /= ws;
            }
        }
        for c in 0..29 {
            let mut acc = 0.0;
            for i in 0..len {
                acc += w[i] * st.marg_basis[(arr[i] - 1) * 29 + c];
            }
            out[out_pos] = acc;
            out_pos += 1;
        }
    }

    let lj = len.saturating_sub(1);
    for &tau in &taus {
        if lj == 0 {
            out_pos += 4;
            continue;
        }
        let mut w = vec![0.0_f64; lj];
        let mut ws = 0.0;
        for (i, wi_slot) in w.iter_mut().enumerate() {
            let wi = (-(i as f64) / tau).exp();
            *wi_slot = wi;
            ws += wi;
        }
        for wi in &mut w {
            *wi /= ws;
        }
        for pwr in 1..=4_i32 {
            let mut acc = 0.0;
            for i in 0..lj {
                let dj = arr[i + 1].abs_diff(arr[i]) as f64 / 355.0;
                acc += w[i] * dj.powi(pwr);
            }
            out[out_pos] = acc;
            out_pos += 1;
        }
    }
    out
}

pub(super) fn fast_extract_cdf225(order: &[usize], marg99: &[f64], hazard: &[f64]) -> Vec<f64> {
    let st = static_tables();
    let n = order.len();
    let mut out = vec![0.0_f64; 225];

    let mut h_sum = 0.0;
    let mut wb_sum = [0.0_f64; 32];
    let mut wb2_sum = [0.0_f64; 32];
    for (z, &hz) in hazard.iter().enumerate() {
        h_sum += hz;
        let bo = z * 32;
        for c in 0..32 {
            let b = st.res_basis[bo + c];
            wb_sum[c] += hz * b;
            wb2_sum[c] += hz * b * b;
        }
    }

    let mut total = vec![0.0_f64; n];
    let mut cum_chosen = 0.0;
    for t in 0..n {
        total[t] = (h_sum - cum_chosen).max(1e-9);
        cum_chosen += hazard[order[t]];
    }

    let mut residual = vec![0.0_f64; n * 32];
    let mut variance = vec![0.0_f64; n * 32];
    let mut already = [0.0_f64; 32];
    let mut already2 = [0.0_f64; 32];
    for t in 0..n {
        let z = order[t];
        let hz = hazard[z];
        let tot = total[t];
        let bo = z * 32;
        let ro = t * 32;
        for c in 0..32 {
            let b = st.res_basis[bo + c];
            let ex = (wb_sum[c] - already[c]) / tot;
            let vr = ((wb2_sum[c] - already2[c]) / tot - ex * ex).max(0.0);
            residual[ro + c] = b - ex;
            variance[ro + c] = vr;
            already[c] += hz * b;
            already2[c] += hz * b * b;
        }
    }

    let mut out_off = 0;
    for &tau in &RES_SCALES {
        let mut w = vec![0.0_f64; n];
        let mut w2 = vec![0.0_f64; n];
        for t in 0..n {
            let wt = (-(t as f64) / tau).exp();
            w[t] = wt;
            w2[t] = wt * wt;
        }
        for c in 0..32 {
            let mut num = 0.0;
            let mut vsum = 0.0;
            for t in 0..n {
                num += w[t] * residual[t * 32 + c];
                vsum += w2[t] * variance[t * 32 + c];
            }
            out[out_off] = num / (vsum + 0.1).sqrt();
            out_off += 1;
        }
    }

    out[out_off..out_off + 99].copy_from_slice(&marg99[..99]);
    out_off += 99;

    let mut rank_pos = [n; DIMENSION];
    for (t, &z) in order.iter().enumerate() {
        rank_pos[z] = t;
    }

    let mut prob = vec![0.0_f64; n * DIMENSION];
    for (t, &tot) in total.iter().enumerate() {
        let po = t * DIMENSION;
        let mut p_sum = 0.0;
        for z in 0..DIMENSION {
            if t <= rank_pos[z] {
                let pv = hazard[z] / tot;
                prob[po + z] = pv;
                p_sum += pv;
            }
        }
        for z in 0..DIMENSION {
            prob[po + z] /= p_sum;
        }
    }

    let mut h_perm: [usize; DIMENSION] = std::array::from_fn(|i| i);
    h_perm.sort_by(|&a, &b| hazard[a].total_cmp(&hazard[b]).then(a.cmp(&b)));
    let mut inv_h_perm = [0_usize; DIMENSION];
    for (i, &p) in h_perm.iter().enumerate() {
        inv_h_perm[p] = i;
    }

    let mut u_mat = vec![0.0_f64; n * 5];
    let mut s_mat = vec![0.0_f64; n * 5];

    for pi in 0..3 {
        let perm = &st.cdf_perms[pi];
        let inv_p = &st.inv_cdf_perms[pi];
        for t in 0..n {
            let po = t * DIMENSION;
            let target_idx = inv_p[order[t]];
            let mut cs = 0.0;
            for j in 0..=target_idx {
                cs += prob[po + perm[j]];
            }
            u_mat[t * 5 + pi] = cs;
            s_mat[t * 5 + pi] = prob[po + perm[target_idx]];
        }
    }

    for t in 0..n {
        let prev = if t == 0 { 177 } else { order[t - 1] };
        let jo_off = prev * DIMENSION;
        let target_idx = usize::from(st.inv_jump_order[jo_off + order[t]]);
        let po = t * DIMENSION;
        let mut cs = 0.0;
        for j in 0..=target_idx {
            cs += prob[po + usize::from(st.jump_order[jo_off + j])];
        }
        u_mat[t * 5 + 3] = cs;
        s_mat[t * 5 + 3] = prob[po + usize::from(st.jump_order[jo_off + target_idx])];
    }

    for t in 0..n {
        let po = t * DIMENSION;
        let target_idx = inv_h_perm[order[t]];
        let mut cs = 0.0;
        for j in 0..=target_idx {
            cs += prob[po + h_perm[j]];
        }
        u_mat[t * 5 + 4] = cs;
        s_mat[t * 5 + 4] = prob[po + h_perm[target_idx]];
    }

    let m5 = n * 5;
    let mut hi = vec![0.0_f64; m5];
    let mut lo = vec![0.0_f64; m5];
    for i in 0..m5 {
        hi[i] = 2.0 * u_mat[i] - 1.0;
        lo[i] = 2.0 * (u_mat[i] - s_mat[i]) - 1.0;
    }
    let mut p_hi = vec![vec![1.0_f64; m5], hi.clone()];
    let mut p_lo = vec![vec![1.0_f64; m5], lo.clone()];
    for k in 1..7 {
        let mut next_hi = vec![0.0_f64; m5];
        let mut next_lo = vec![0.0_f64; m5];
        let kf = k as f64;
        let c1 = 2.0 * kf + 1.0;
        let inv_kp1 = 1.0 / (kf + 1.0);
        let phi_k = &p_hi[k];
        let phi_km1 = &p_hi[k - 1];
        let plo_k = &p_lo[k];
        let plo_km1 = &p_lo[k - 1];
        for i in 0..m5 {
            next_hi[i] = (c1 * hi[i] * phi_k[i] - kf * phi_km1[i]) * inv_kp1;
            next_lo[i] = (c1 * lo[i] * plo_k[i] - kf * plo_km1[i]) * inv_kp1;
        }
        p_hi.push(next_hi);
        p_lo.push(next_lo);
    }

    let mut w16 = vec![0.0_f64; n];
    let mut w16_sq_sum = 0.0;
    for (t, slot) in w16.iter_mut().enumerate() {
        let wt = (-(t as f64) / 16.0).exp();
        *slot = wt;
        w16_sq_sum += wt * wt;
    }

    let mut pit_mat = [0.0_f64; 30];
    for deg in 1..=6 {
        let denom_d = 2.0 * (2.0 * deg as f64 + 1.0);
        let norm_d = (w16_sq_sum / (2.0 * deg as f64 + 1.0) + 0.1).sqrt();
        let phi_p = &p_hi[deg + 1];
        let phi_m = &p_hi[deg - 1];
        let plo_p = &p_lo[deg + 1];
        let plo_m = &p_lo[deg - 1];
        for pi in 0..5 {
            let mut acc = 0.0;
            for (t, &wt) in w16.iter().enumerate() {
                let idx = t * 5 + pi;
                let inv_s = 1.0 / s_mat[idx].max(1e-12);
                let coord_val =
                    ((phi_p[idx] - phi_m[idx]) - (plo_p[idx] - plo_m[idx])) / denom_d * inv_s;
                acc += wt * coord_val;
            }
            pit_mat[pi * 6 + (deg - 1)] = acc / norm_d;
        }
    }
    out[out_off..out_off + 30].copy_from_slice(&pit_mat);
    out
}

pub(super) fn fast_full_residual(order: &[usize], hazard: &[f64]) -> Vec<f64> {
    let n = order.len();
    let h_sum: f64 = hazard.iter().sum();
    let mut total = vec![0.0_f64; n];
    let mut cum = 0.0;
    for t in 0..n {
        total[t] = (h_sum - cum).max(1e-12);
        cum += hazard[order[t]];
    }
    let mut m_steps = [n; DIMENSION];
    for (t, &z) in order.iter().enumerate() {
        m_steps[z] = t + 1;
    }

    let mut out = vec![0.0_f64; DIMENSION * 3];
    for (si, &tau) in RES_SCALES.iter().enumerate() {
        let mut w = vec![0.0_f64; n];
        let mut a = vec![0.0_f64; n + 1];
        let mut b = vec![0.0_f64; n + 1];
        let mut c = vec![0.0_f64; n + 1];
        for t in 0..n {
            let wt = (-(t as f64) / tau).exp();
            let w2 = wt * wt;
            let tot = total[t];
            w[t] = wt;
            a[t + 1] = a[t] + wt / tot;
            b[t + 1] = b[t] + w2 / tot;
            c[t + 1] = c[t] + w2 / (tot * tot);
        }
        let mut num = vec![0.0_f64; DIMENSION];
        for z in 0..DIMENSION {
            num[z] = -hazard[z] * a[m_steps[z]];
        }
        for t in 0..n {
            num[order[t]] += w[t];
        }
        let off = si * DIMENSION;
        for z in 0..DIMENSION {
            let hz = hazard[z];
            let ms = m_steps[z];
            let vr = (hz * b[ms] - hz * hz * c[ms]).max(0.0);
            out[off + z] = num[z] / (vr + 0.1).sqrt();
        }
    }
    out
}

pub(super) fn extract_sibling_open(arr: &[usize], hazard: &[f64]) -> Vec<f64> {
    let lp = arr.len().min(360);
    let sub = &arr[..lp];
    let mut z0 = Vec::with_capacity(lp);
    let mut b64 = Vec::with_capacity(lp);
    let mut dec = Vec::with_capacity(lp);
    let mut m10 = Vec::with_capacity(lp);
    for &v in sub {
        let z = v - 1;
        z0.push(z);
        b64.push((z * 64) / DIMENSION);
        dec.push(v / 10);
        m10.push(v % 10);
    }

    let mut out = vec![0.0_f64; 2105];
    let mut pos = 0;
    for tau in [3.0_f64, 10.0, 35.0] {
        let mut w = vec![0.0_f64; lp];
        let mut w_sum = 0.0;
        for (t, slot) in w.iter_mut().enumerate() {
            let wt = (-(t as f64) / tau).exp();
            *slot = wt;
            w_sum += wt;
        }
        let mut c_tok = [0.0_f64; DIMENSION];
        let mut c_b64 = [0.0_f64; 64];
        let mut c_dec = [0.0_f64; 36];
        let mut c_m10 = [0.0_f64; 10];
        for t in 0..lp {
            let wn = w[t] / w_sum;
            c_tok[z0[t]] += wn;
            c_b64[b64[t]] += wn;
            c_dec[dec[t]] += wn;
            c_m10[m10[t]] += wn;
        }
        for &v in &c_tok {
            out[pos] = (v + 1e-4).sqrt();
            pos += 1;
        }
        for &v in &c_b64 {
            out[pos] = (v + 1e-3).sqrt();
            pos += 1;
        }
        for &v in &c_dec {
            out[pos] = (v + 1e-3).sqrt();
            pos += 1;
        }
        for &v in &c_m10 {
            out[pos] = (v + 2e-3).sqrt();
            pos += 1;
        }
    }

    let order = distinct_order(sub);
    let n = order.len();
    let h_sum: f64 = hazard.iter().sum();
    let mut total = vec![0.0_f64; n];
    let mut cum = 0.0;
    for t in 0..n {
        total[t] = (h_sum - cum).max(1e-12);
        cum += hazard[order[t]];
    }
    let mut m_steps = [n; DIMENSION];
    for (t, &z) in order.iter().enumerate() {
        m_steps[z] = t + 1;
    }

    for tau in [4.5_f64, 10.0] {
        let mut w = vec![0.0_f64; n];
        let mut a = vec![0.0_f64; n + 1];
        let mut b = vec![0.0_f64; n + 1];
        let mut c = vec![0.0_f64; n + 1];
        for t in 0..n {
            let wt = (-(t as f64) / tau).exp();
            let w2 = wt * wt;
            let tot = total[t];
            w[t] = wt;
            a[t + 1] = a[t] + wt / tot;
            b[t + 1] = b[t] + w2 / tot;
            c[t + 1] = c[t] + w2 / (tot * tot);
        }
        let mut num = [0.0_f64; DIMENSION];
        for z in 0..DIMENSION {
            num[z] = -hazard[z] * a[m_steps[z]];
        }
        for t in 0..n {
            num[order[t]] += w[t];
        }
        for z in 0..DIMENSION {
            let hz = hazard[z];
            let ms = m_steps[z];
            let vr = (hz * b[ms] - hz * hz * c[ms]).max(0.0);
            out[pos] = num[z] / (vr + 0.08).sqrt();
            pos += 1;
        }
    }
    out
}

pub(super) fn extract_windowed_cdf_lex_orders(
    arr: &[usize],
    order_full: &[usize],
    marg99_full: &[f64],
    hazard: &[f64],
) -> WindowedCdfLex {
    if arr.len() <= 460 {
        return WindowedCdfLex {
            cdf: fast_extract_cdf225(order_full, marg99_full, hazard),
            lex: fast_full_residual(order_full, hazard),
            orders: vec![order_full.to_vec()],
        };
    }
    let n_win = 2.max((arr.len() as f64 / 325.0 + 0.5).floor() as usize);
    let chunks = split_chunks(arr, n_win);
    let mut cdfs = Vec::new();
    let mut lexs = Vec::new();
    let mut orders = Vec::new();
    for ch in chunks {
        if ch.len() >= 50 {
            let ord_c = distinct_order(ch);
            let m99_c = precompute_cdf_marg99(ch);
            cdfs.push(fast_extract_cdf225(&ord_c, &m99_c, hazard));
            lexs.push(fast_full_residual(&ord_c, hazard));
            orders.push(ord_c);
        }
    }
    if cdfs.is_empty() {
        return WindowedCdfLex {
            cdf: fast_extract_cdf225(order_full, marg99_full, hazard),
            lex: fast_full_residual(order_full, hazard),
            orders: vec![order_full.to_vec()],
        };
    }
    let mut cdf_avg = vec![0.0_f64; 225];
    let mut lex_avg = vec![0.0_f64; 1065];
    let inv_k = 1.0 / cdfs.len() as f64;
    for k in 0..cdfs.len() {
        for j in 0..225 {
            cdf_avg[j] += cdfs[k][j] * inv_k;
        }
        for j in 0..1065 {
            lex_avg[j] += lexs[k][j] * inv_k;
        }
    }
    WindowedCdfLex {
        cdf: cdf_avg,
        lex: lex_avg,
        orders,
    }
}

fn periodogram16(zc_scaled: &[f64]) -> Vec<f64> {
    let mut pwr = vec![0.0_f64; 16];
    let mut p_sum = 0.0;
    for (m, slot) in pwr.iter_mut().enumerate() {
        let freq = (2.0 * std::f64::consts::PI * (m + 1) as f64) / 34.0;
        let (mut re, mut im) = (0.0, 0.0);
        for (t, &v) in zc_scaled.iter().enumerate() {
            let ang = freq * t as f64;
            re += v * ang.cos();
            im += v * ang.sin();
        }
        let pm = re * re + im * im;
        *slot = pm;
        p_sum += pm;
    }
    let den = p_sum + 1e-9;
    for slot in &mut pwr {
        *slot /= den;
    }
    pwr
}

fn build_unique_sorted_counts(raw_idx: &[i32]) -> (Vec<i32>, Vec<f64>) {
    if raw_idx.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut sorted = raw_idx.to_vec();
    sorted.sort_unstable();
    let mut idx_out = Vec::new();
    let mut cnt_out = Vec::new();
    let mut cur = sorted[0];
    let mut count = 1_usize;
    for &v in &sorted[1..] {
        if v == cur {
            count += 1;
        } else {
            idx_out.push(cur);
            cnt_out.push(count as f64);
            cur = v;
            count = 1;
        }
    }
    idx_out.push(cur);
    cnt_out.push(count as f64);
    (idx_out, cnt_out)
}

fn hellinger_counts(counts: &[f64], alpha: f64) -> Vec<f64> {
    let mut out = vec![0.0_f64; counts.len()];
    let mut c_sum = 0.0;
    for (i, &c) in counts.iter().enumerate() {
        let ci = c + alpha;
        out[i] = ci;
        c_sum += ci;
    }
    let inv_sum = 1.0 / c_sum;
    for slot in &mut out {
        *slot = (*slot * inv_sum).sqrt();
    }
    out
}

fn indep_res2(a: &[usize], b: &[usize], na: usize, nb: usize) -> Vec<f64> {
    let n = a.len();
    let mut out = vec![0.0_f64; na * nb];
    if n < 1 {
        return out;
    }
    let inv_n = 1.0 / n as f64;
    let mut ca = vec![0.0_f64; na];
    let mut cb = vec![0.0_f64; nb];
    let mut obs = vec![0.0_f64; na * nb];
    for t in 0..n {
        let ai = a[t];
        let bi = b[t];
        ca[ai] += 1.0;
        cb[bi] += 1.0;
        obs[ai * nb + bi] += 1.0;
    }
    let inv_den_a = 1.0 / (n as f64 + 0.5 * na as f64);
    let inv_den_b = 1.0 / (n as f64 + 0.5 * nb as f64);
    let pa: Vec<f64> = ca.iter().map(|&c| (c + 0.5) * inv_den_a).collect();
    let pb: Vec<f64> = cb.iter().map(|&c| (c + 0.5) * inv_den_b).collect();
    for (i, &pai) in pa.iter().enumerate() {
        let row_off = i * nb;
        for (j, &pbj) in pb.iter().enumerate() {
            let idx = row_off + j;
            let ob = obs[idx] * inv_n;
            let ex = pai * pbj;
            out[idx] = (ob - ex) / (ex * inv_n + 1e-3).sqrt();
        }
    }
    out
}

fn pair_rate(cnt: &[f64], denom_pairs: f64) -> f64 {
    let mut s = 0.0;
    for &c in cnt {
        s += c * (c - 1.0);
    }
    s / denom_pairs
}

pub(super) fn extract_taboo_fast(arr: &[usize]) -> Vec<f64> {
    let st = static_tables();
    let len = arr.len();
    let mut z0 = Vec::with_capacity(len);
    let mut b32 = Vec::with_capacity(len);
    let mut b16 = Vec::with_capacity(len);
    let mut b8 = Vec::with_capacity(len);
    let mut un = Vec::with_capacity(len);
    let mut te = Vec::with_capacity(len);
    let mut hu = Vec::with_capacity(len);
    let mut dl = Vec::with_capacity(len);
    let mut m2 = Vec::with_capacity(len);
    let mut m5 = Vec::with_capacity(len);
    let mut m8 = Vec::with_capacity(len);

    let mut cnt355 = [0.0_f64; DIMENSION];
    let mut c_b32 = [0.0_f64; 32];
    let mut c_b16 = [0.0_f64; 16];
    let mut c_b8 = [0.0_f64; 8];
    let mut c_un = [0.0_f64; 10];
    let mut c_te = [0.0_f64; 10];
    let mut c_hu = [0.0_f64; 4];
    let mut c_dl = [0.0_f64; 3];
    let mut c_m2 = [0.0_f64; 2];
    let mut c_m5 = [0.0_f64; 5];
    let mut c_m8 = [0.0_f64; 8];

    for &v in arr {
        let z = v - 1;
        z0.push(z);
        cnt355[z] += 1.0;
        let zb32 = (z * 32) / DIMENSION;
        b32.push(zb32);
        c_b32[zb32] += 1.0;
        let zb16 = (z * 16) / DIMENSION;
        b16.push(zb16);
        c_b16[zb16] += 1.0;
        let zb8 = (z * 8) / DIMENSION;
        b8.push(zb8);
        c_b8[zb8] += 1.0;
        let zu = st.unit[z];
        un.push(zu);
        c_un[zu] += 1.0;
        let zt = st.ten[z];
        te.push(zt);
        c_te[zt] += 1.0;
        let zh = st.hund[z];
        hu.push(zh);
        c_hu[zh] += 1.0;
        let zd = st.dlen[z];
        dl.push(zd);
        c_dl[zd] += 1.0;
        let vm2 = v & 1;
        m2.push(vm2);
        c_m2[vm2] += 1.0;
        let vm5 = v % 5;
        m5.push(vm5);
        c_m5[vm5] += 1.0;
        let vm8 = v & 7;
        m8.push(vm8);
        c_m8[vm8] += 1.0;
    }

    let mut cs355 = [0.0_f64; DIMENSION + 1];
    for z in 0..DIMENSION {
        cs355[z + 1] = cs355[z] + cnt355[z];
    }
    let denom_pairs = ((len * len.saturating_sub(1)) as f64).max(1.0);

    let e0_disc = [
        pair_rate(&cnt355, denom_pairs),
        pair_rate(&c_b32, denom_pairs),
        pair_rate(&c_b16, denom_pairs),
        pair_rate(&c_b8, denom_pairs),
        pair_rate(&c_un, denom_pairs),
        pair_rate(&c_te, denom_pairs),
        pair_rate(&c_hu, denom_pairs),
        pair_rate(&c_dl, denom_pairs),
        pair_rate(&c_m2, denom_pairs),
        pair_rate(&c_m5, denom_pairs),
        pair_rate(&c_m8, denom_pairs),
    ];
    let vb_disc: [f64; 11] = std::array::from_fn(|d| (e0_disc[d] * (1.0 - e0_disc[d])).max(1e-4));

    let mut e0_prox = [0.0_f64; 5];
    let mut vb_prox = [0.0_f64; 5];
    for ri in 0..5 {
        let mut dot = 0.0;
        for z in 0..DIMENSION {
            dot += cnt355[z] * (cs355[st.prox_hi[ri][z]] - cs355[st.prox_lo[ri][z]]);
        }
        e0_prox[ri] = ((dot - len as f64) / denom_pairs).max(0.0);
        vb_prox[ri] = (e0_prox[ri] * (1.0 - e0_prox[ri])).max(1e-4);
    }

    let max_k = 36.min(len.saturating_sub(1));
    let mut disc_out = vec![0.0_f64; 11 * 18];
    let mut prox_out = vec![0.0_f64; 5 * 18];
    let mut win_out = vec![0.0_f64; 35];

    if max_k >= 1 {
        let mut cnt_d_all = vec![0.0_f64; 11 * max_k];
        let mut cnt_p_all = vec![0.0_f64; 5 * max_k];
        let chans: [&[usize]; 11] = [&z0, &b32, &b16, &b8, &un, &te, &hu, &dl, &m2, &m5, &m8];
        for k in 1..=max_k {
            let lk = k - 1;
            for (d, ch) in chans.iter().enumerate() {
                let mut hits = 0_usize;
                for t in k..len {
                    if ch[t] == ch[t - k] {
                        hits += 1;
                    }
                }
                cnt_d_all[d * max_k + lk] = hits as f64;
            }
            let (mut p0, mut p1, mut p2, mut p3, mut p4) = (0_usize, 0, 0, 0, 0);
            for t in k..len {
                let ad = arr[t].abs_diff(arr[t - k]);
                if ad <= 25 {
                    p4 += 1;
                    if ad <= 12 {
                        p3 += 1;
                        if ad <= 5 {
                            p2 += 1;
                            if ad <= 2 {
                                p1 += 1;
                                if ad <= 1 {
                                    p0 += 1;
                                }
                            }
                        }
                    }
                }
            }
            cnt_p_all[lk] = p0 as f64;
            cnt_p_all[max_k + lk] = p1 as f64;
            cnt_p_all[2 * max_k + lk] = p2 as f64;
            cnt_p_all[3 * max_k + lk] = p3 as f64;
            cnt_p_all[4 * max_k + lk] = p4 as f64;
        }

        let k16 = 16.min(max_k);
        for lk in 0..k16 {
            let inv_nk = 1.0 / (len - (lk + 1)) as f64;
            for d in 0..11 {
                disc_out[d * 18 + lk] = (cnt_d_all[d * max_k + lk] * inv_nk - e0_disc[d])
                    / (vb_disc[d] * inv_nk + 2e-4).sqrt();
            }
            for ri in 0..5 {
                prox_out[ri * 18 + lk] = (cnt_p_all[ri * max_k + lk] * inv_nk - e0_prox[ri])
                    / (vb_prox[ri] * inv_nk + 2e-4).sqrt();
            }
        }

        if max_k >= 17 {
            let k_hi1 = 24.min(max_k);
            let sum_n1: f64 = (17..=k_hi1).map(|k| (len - k) as f64).sum();
            let inv_b1 = 1.0 / sum_n1;
            for d in 0..11 {
                let s: f64 = (16..k_hi1).map(|lk| cnt_d_all[d * max_k + lk]).sum();
                disc_out[d * 18 + 16] =
                    (s * inv_b1 - e0_disc[d]) / (vb_disc[d] * inv_b1 + 2e-4).sqrt();
            }
            for ri in 0..5 {
                let s: f64 = (16..k_hi1).map(|lk| cnt_p_all[ri * max_k + lk]).sum();
                prox_out[ri * 18 + 16] =
                    (s * inv_b1 - e0_prox[ri]) / (vb_prox[ri] * inv_b1 + 2e-4).sqrt();
            }
        }

        if max_k >= 25 {
            let sum_n2: f64 = (25..=max_k).map(|k| (len - k) as f64).sum();
            let inv_b2 = 1.0 / sum_n2;
            for d in 0..11 {
                let s: f64 = (24..max_k).map(|lk| cnt_d_all[d * max_k + lk]).sum();
                disc_out[d * 18 + 17] =
                    (s * inv_b2 - e0_disc[d]) / (vb_disc[d] * inv_b2 + 2e-4).sqrt();
            }
            for ri in 0..5 {
                let s: f64 = (24..max_k).map(|lk| cnt_p_all[ri * max_k + lk]).sum();
                prox_out[ri * 18 + 17] =
                    (s * inv_b2 - e0_prox[ri]) / (vb_prox[ri] * inv_b2 + 2e-4).sqrt();
            }
        }

        let max_w = 20.min(max_k);
        if max_w >= 3 {
            let mut min_hit_mat = vec![99_u8; len * 7];
            for t in 1..len {
                let lim_k = max_w.min(t);
                let ro = t * 7;
                for k in 1..=lim_k {
                    let prev = t - k;
                    let ku = k as u8;
                    let ad = arr[t].abs_diff(arr[prev]);
                    if min_hit_mat[ro] > ku && z0[t] == z0[prev] {
                        min_hit_mat[ro] = ku;
                    }
                    if min_hit_mat[ro + 1] > ku && ad <= 2 {
                        min_hit_mat[ro + 1] = ku;
                    }
                    if min_hit_mat[ro + 2] > ku && ad <= 5 {
                        min_hit_mat[ro + 2] = ku;
                    }
                    if min_hit_mat[ro + 3] > ku && ad <= 12 {
                        min_hit_mat[ro + 3] = ku;
                    }
                    if min_hit_mat[ro + 4] > ku && un[t] == un[prev] {
                        min_hit_mat[ro + 4] = ku;
                    }
                    if min_hit_mat[ro + 5] > ku && te[t] == te[prev] {
                        min_hit_mat[ro + 5] = ku;
                    }
                    if min_hit_mat[ro + 6] > ku && b16[t] == b16[prev] {
                        min_hit_mat[ro + 6] = ku;
                    }
                }
            }
            let base_es = [
                e0_disc[0], e0_prox[1], e0_prox[2], e0_prox[3], e0_disc[4], e0_disc[5], e0_disc[2],
            ];
            let one_minus_e: [f64; 7] = std::array::from_fn(|i| 1.0 - base_es[i].clamp(0.0, 0.999));
            let mut pos_w = 0;
            for w_win in [3_usize, 5, 8, 12, 20] {
                if len > w_win {
                    let nw = (len - w_win) as f64;
                    for ch in 0..7 {
                        let mut hits = 0_usize;
                        for t in w_win..len {
                            if usize::from(min_hit_mat[t * 7 + ch]) <= w_win {
                                hits += 1;
                            }
                        }
                        let obs_w = hits as f64 / nw;
                        let ew = 1.0 - one_minus_e[ch].powi(w_win as i32);
                        let vw = (ew * (1.0 - ew)).max(1e-4);
                        win_out[pos_w + ch] = (obs_w - ew) / (vw / nw + 5e-4).sqrt();
                    }
                }
                pos_w += 7;
            }
        }
    }

    let mut out = Vec::with_capacity(disc_out.len() + prox_out.len() + win_out.len());
    out.extend_from_slice(&disc_out);
    out.extend_from_slice(&prox_out);
    out.extend_from_slice(&win_out);
    out
}

pub(super) fn extract_seq_grammar(arr: &[usize]) -> Vec<f64> {
    let st = static_tables();
    let len = arr.len();
    let mut z0 = Vec::with_capacity(len);
    let mut b16 = Vec::with_capacity(len);
    let mut un = Vec::with_capacity(len);
    let mut te = Vec::with_capacity(len);
    let mut hu = Vec::with_capacity(len);
    let mut dl = Vec::with_capacity(len);
    let mut ds = Vec::with_capacity(len);
    let mut m5 = Vec::with_capacity(len);
    let mut m2_i = Vec::with_capacity(len);
    let mut c_dl = [0.0_f64; 3];
    let mut c_hu = [0.0_f64; 4];
    let mut c_ds = [0.0_f64; 20];

    let mut n_ge10 = 0_usize;
    for &v in arr {
        let z = v - 1;
        z0.push(z);
        b16.push((z * 16) / DIMENSION);
        let zu = st.unit[z];
        let zt = st.ten[z];
        let zh = st.hund[z];
        let zd = st.dlen[z];
        let zds = st.dsum[z] - 1;
        un.push(zu);
        te.push(zt);
        hu.push(zh);
        dl.push(zd);
        ds.push(zds);
        m5.push(v % 5);
        m2_i.push(v & 1);
        c_dl[zd] += 1.0;
        c_hu[zh] += 1.0;
        c_ds[zds] += 1.0;
        if v >= 10 {
            n_ge10 += 1;
        }
    }

    let mut out = Vec::with_capacity(1401);
    if len > 1 {
        out.extend(indep_res2(&b16[..len - 1], &b16[1..], 16, 16));
    } else {
        out.resize(out.len() + 256, 0.0);
    }
    if len > 2 {
        out.extend(indep_res2(&b16[..len - 2], &b16[2..], 16, 16));
    } else {
        out.resize(out.len() + 256, 0.0);
    }
    if len > 1 {
        out.extend(indep_res2(&un[..len - 1], &un[1..], 10, 10));
    } else {
        out.resize(out.len() + 100, 0.0);
    }
    if len > 2 {
        out.extend(indep_res2(&un[..len - 2], &un[2..], 10, 10));
    } else {
        out.resize(out.len() + 100, 0.0);
    }

    let mut cnt_dl3 = [0.0_f64; 27];
    let mut cnt_hu3 = [0.0_f64; 64];
    if len >= 3 {
        out.extend(indep_res2(&dl[..len - 1], &dl[1..], 3, 3));
        let inv_dl_den = 1.0 / (len as f64 + 1.5);
        let p_dl: [f64; 3] = std::array::from_fn(|i| (c_dl[i] + 0.5) * inv_dl_den);
        for t in 0..len - 2 {
            cnt_dl3[(dl[t] * 3 + dl[t + 1]) * 3 + dl[t + 2]] += 1.0;
        }
        let inv_l2 = 1.0 / (len - 2) as f64;
        for i in 0..3 {
            for j in 0..3 {
                let pij = p_dl[i] * p_dl[j];
                for (k, &pk) in p_dl.iter().enumerate() {
                    let idx = (i * 3 + j) * 3 + k;
                    let ex = pij * pk;
                    out.push((cnt_dl3[idx] * inv_l2 - ex) / (ex * inv_l2 + 1e-3).sqrt());
                }
            }
        }

        out.extend(indep_res2(&hu[..len - 1], &hu[1..], 4, 4));
        out.extend(indep_res2(&hu[..len - 2], &hu[2..], 4, 4));
        let inv_hu_den = 1.0 / (len as f64 + 2.0);
        let p_hu: [f64; 4] = std::array::from_fn(|i| (c_hu[i] + 0.5) * inv_hu_den);
        for t in 0..len - 2 {
            cnt_hu3[(hu[t] * 4 + hu[t + 1]) * 4 + hu[t + 2]] += 1.0;
        }
        for i in 0..4 {
            for j in 0..4 {
                let pij = p_hu[i] * p_hu[j];
                for (k, &pk) in p_hu.iter().enumerate() {
                    let idx = (i * 4 + j) * 4 + k;
                    let ex = pij * pk;
                    out.push((cnt_hu3[idx] * inv_l2 - ex) / (ex * inv_l2 + 1e-3).sqrt());
                }
            }
        }
    } else {
        out.resize(out.len() + 132, 0.0);
    }

    let mut te_ge = Vec::with_capacity(n_ge10);
    let mut un_ge = Vec::with_capacity(n_ge10);
    for t in 0..len {
        if arr[t] >= 10 {
            te_ge.push(te[t]);
            un_ge.push(un[t]);
        }
    }
    if n_ge10 >= 5 {
        out.extend(indep_res2(&te_ge, &un_ge, 10, 10));
    } else {
        out.resize(out.len() + 100, 0.0);
    }

    if len >= 3 {
        out.extend(indep_res2(&m5[..len - 1], &m5[1..], 5, 5));
        out.extend(hellinger_counts(&c_ds, 0.15));
    } else {
        out.resize(out.len() + 45, 0.0);
    }

    let mut a9 = vec![0.0_f64; 9 * len];
    for t in 0..len {
        let z = z0[t];
        let odd = m2_i[t] as f64;
        let is_m5 = m5[t] == 0;
        a9[t] = odd;
        a9[len + t] = if is_m5 { 1.0 } else { 0.0 };
        a9[2 * len + t] = if un[t] == 0 { 1.0 } else { 0.0 };
        a9[3 * len + t] = if m2_i[t] == 1 && !is_m5 { 1.0 } else { 0.0 };
        a9[4 * len + t] = st.is_prime[z];
        a9[5 * len + t] = st.is_repdigit[z];
        a9[6 * len + t] = st.is_palin[z];
        a9[7 * len + t] = st.is_asc[z];
        a9[8 * len + t] = st.is_desc[z];
    }
    for r in 0..9 {
        let ro = r * len;
        let s: f64 = a9[ro..ro + len].iter().sum();
        let mv = if len > 0 { s / len as f64 } else { 0.0 };
        let mut ac = 0.0;
        if len >= 2 {
            let mut sp = 0.0;
            for t in 0..len - 1 {
                sp += a9[ro + t] * a9[ro + t + 1];
            }
            let c1 = sp / (len - 1) as f64 - mv * mv;
            ac = c1 / ((mv * (1.0 - mv)).max(1e-3) / (len - 1) as f64 + 1e-3).sqrt();
        }
        out.push(mv);
        out.push(ac);
    }

    let (mut cnt_all_odd, mut cnt_all_even, mut cnt_un_eq_te) = (0_usize, 0_usize, 0_usize);
    let (mut cnt_ge100_dup, mut cnt_mod25, mut cnt_mod12) = (0_usize, 0_usize, 0_usize);
    for t in 0..len {
        let v = arr[t];
        let uo = un[t] & 1;
        let to = te[t] & 1;
        let ho = hu[t] & 1;
        let ao = if v >= 100 {
            uo & to & ho
        } else if v >= 10 {
            uo & to
        } else {
            uo
        };
        let ae = if v >= 100 {
            (1 - uo) & (1 - to) & (1 - ho)
        } else if v >= 10 {
            (1 - uo) & (1 - to)
        } else {
            1 - uo
        };
        if ao != 0 {
            cnt_all_odd += 1;
        }
        if ae != 0 {
            cnt_all_even += 1;
        }
        if un[t] == te[t] {
            cnt_un_eq_te += 1;
        }
        if v >= 100 && (hu[t] == te[t] || te[t] == un[t] || hu[t] == un[t]) {
            cnt_ge100_dup += 1;
        }
        if v.is_multiple_of(25) {
            cnt_mod25 += 1;
        }
        if v.is_multiple_of(12) {
            cnt_mod12 += 1;
        }
    }
    let inv_l = 1.0 / len.max(1) as f64;
    out.push(cnt_all_odd as f64 * inv_l);
    out.push(cnt_all_even as f64 * inv_l);
    out.push(if len > 0 {
        cnt_un_eq_te as f64 * inv_l
    } else {
        0.0
    });
    out.push(cnt_ge100_dup as f64 * inv_l);
    out.push(cnt_mod25 as f64 * inv_l);
    out.push(cnt_mod12 as f64 * inv_l);

    out.extend(hellinger_counts(&c_dl, 0.25));
    if len >= 4 {
        let mut c_dl2 = [0.0_f64; 9];
        let mut c_dl4 = [0.0_f64; 81];
        for t in 0..len - 1 {
            c_dl2[dl[t] * 3 + dl[t + 1]] += 1.0;
        }
        for t in 0..len - 3 {
            c_dl4[((dl[t] * 3 + dl[t + 1]) * 3 + dl[t + 2]) * 3 + dl[t + 3]] += 1.0;
        }
        out.extend(hellinger_counts(&c_dl2, 0.20));
        out.extend(hellinger_counts(&cnt_dl3, 0.12));
        out.extend(hellinger_counts(&c_dl4, 0.06));
    } else {
        out.resize(out.len() + 117, 0.0);
    }

    if len >= 3 {
        let mut c_hu2_l1 = [0.0_f64; 16];
        let mut c_hu2_l2 = [0.0_f64; 16];
        for t in 0..len - 1 {
            c_hu2_l1[hu[t] * 4 + hu[t + 1]] += 1.0;
        }
        for t in 0..len - 2 {
            c_hu2_l2[hu[t] * 4 + hu[t + 2]] += 1.0;
        }
        out.extend(hellinger_counts(&c_hu2_l1, 0.15));
        out.extend(hellinger_counts(&c_hu2_l2, 0.15));
        out.extend(hellinger_counts(&cnt_hu3, 0.08));
    } else {
        out.resize(out.len() + 96, 0.0);
    }

    if n_ge10 >= 5 {
        let mut c_te_un = [0.0_f64; 100];
        for i in 0..n_ge10 {
            c_te_un[te_ge[i] * 10 + un_ge[i]] += 1.0;
        }
        out.extend(hellinger_counts(&c_te_un, 0.08));
    } else {
        out.resize(out.len() + 100, 0.1);
    }

    if len >= 4 {
        let mut c_m23 = [0.0_f64; 8];
        let mut c_m24 = [0.0_f64; 16];
        for t in 0..len - 2 {
            c_m23[(m2_i[t] * 2 + m2_i[t + 1]) * 2 + m2_i[t + 2]] += 1.0;
        }
        for t in 0..len - 3 {
            c_m24[((m2_i[t] * 2 + m2_i[t + 1]) * 2 + m2_i[t + 2]) * 2 + m2_i[t + 3]] += 1.0;
        }
        let m3_arr: Vec<usize> = arr.iter().map(|&v| v % 3).collect();
        let m4_arr: Vec<usize> = arr.iter().map(|&v| v & 3).collect();
        let mut c_ds_diff = [0.0_f64; 24];
        for t in 0..len - 1 {
            let dd = (ds[t + 1] as isize - ds[t] as isize + 12).clamp(0, 23) as usize;
            c_ds_diff[dd] += 1.0;
        }
        out.extend(hellinger_counts(&c_m23, 0.20));
        out.extend(hellinger_counts(&c_m24, 0.15));
        out.extend(indep_res2(&m3_arr[..len - 1], &m3_arr[1..], 3, 3));
        let m4_res = indep_res2(&m4_arr[..len - 1], &m4_arr[1..], 4, 4);
        out.extend_from_slice(&m4_res[..15]);
        out.extend(hellinger_counts(&c_ds_diff, 0.15));
    } else {
        out.resize(out.len() + 72, 0.0);
    }

    out
}

pub(super) fn extract_sparse_seq_events(arr: &[usize]) -> SparseEvents {
    let st = static_tables();
    let len = arr.len();
    if len < 2 {
        return SparseEvents {
            idx: Vec::new(),
            val: Vec::new(),
        };
    }
    let mut z0 = Vec::with_capacity(len);
    let mut b32 = Vec::with_capacity(len);
    for &v in arr {
        let z = v - 1;
        z0.push(z);
        b32.push((z * 32) / DIMENSION);
    }

    let n1 = len - 1;
    if len < 4 {
        let mut ev1 = vec![0_i32; 3 * n1];
        for t in 0..n1 {
            ev1[t] = (z0[t] * DIMENSION + z0[t + 1]) as i32;
            ev1[n1 + t] = (126_025 + b32[t] * DIMENSION + z0[t + 1]) as i32;
            ev1[2 * n1 + t] = (137_385 + z0[t] * 32 + b32[t + 1]) as i32;
        }
        let (idx, cnt) = build_unique_sorted_counts(&ev1);
        let val = cnt.into_iter().map(|c| c / n1 as f64).collect();
        return SparseEvents { idx, val };
    }

    let mut b16 = Vec::with_capacity(len);
    let mut b8 = Vec::with_capacity(len);
    let mut un = Vec::with_capacity(len);
    let mut te = Vec::with_capacity(len);
    let mut dl = Vec::with_capacity(len);
    for &z in &z0 {
        b16.push((z * 16) / DIMENSION);
        b8.push((z * 8) / DIMENSION);
        un.push(st.unit[z]);
        te.push(st.ten[z]);
        dl.push(st.dlen[z]);
    }

    let mut g_l1 = vec![0_i32; 7 * n1];
    for t in 0..n1 {
        let d1 = arr[t + 1] as isize - arr[t] as isize;
        let d1_idx = (d1 + 354) as usize;
        g_l1[t] = (z0[t] * DIMENSION + z0[t + 1]) as i32;
        g_l1[n1 + t] = (126_025 + b32[t] * DIMENSION + z0[t + 1]) as i32;
        g_l1[2 * n1 + t] = (137_385 + z0[t] * 32 + b32[t + 1]) as i32;
        g_l1[3 * n1 + t] = (171_465 + b32[t] * 32 + b32[t + 1]) as i32;
        g_l1[4 * n1 + t] = (173_769 + d1_idx) as i32;
        g_l1[5 * n1 + t] = (175_187 + b32[t] * 28 + st.step_lut[d1_idx]) as i32;
        g_l1[6 * n1 + t] = (177_595 + (te[t] * 10 + un[t]) * 10 + te[t + 1]) as i32;
    }

    let n2 = len - 2;
    let mut g_l2 = vec![0_i32; 7 * n2];
    for t in 0..n2 {
        let d2 = arr[t + 2] as isize - arr[t] as isize;
        let d2_idx = (d2 + 354) as usize;
        g_l2[t] = (148_745 + b32[t] * DIMENSION + z0[t + 2]) as i32;
        g_l2[n2 + t] = (160_105 + z0[t] * 32 + b32[t + 2]) as i32;
        g_l2[2 * n2 + t] = (172_489 + b32[t] * 32 + b32[t + 2]) as i32;
        g_l2[3 * n2 + t] = (174_478 + d2_idx) as i32;
        g_l2[4 * n2 + t] = (176_083 + (b8[t] * 8 + b8[t + 1]) * 8 + b8[t + 2]) as i32;
        g_l2[5 * n2 + t] = (176_595 + (un[t] * 10 + un[t + 1]) * 10 + un[t + 2]) as i32;
        g_l2[6 * n2 + t] = (178_595 + (dl[t] * 3 + dl[t + 1]) * 3 + dl[t + 2]) as i32;
    }

    let n3 = len - 3;
    let mut g_l3 = Vec::with_capacity(n3);
    for t in 0..n3 {
        g_l3.push((173_513 + b16[t] * 16 + b16[t + 3]) as i32);
    }

    let u1 = build_unique_sorted_counts(&g_l1);
    let u2 = build_unique_sorted_counts(&g_l2);
    let u3 = build_unique_sorted_counts(&g_l3);

    let tot = u1.0.len() + u2.0.len() + u3.0.len();
    let mut c_idx = Vec::with_capacity(tot);
    let mut c_val = Vec::with_capacity(tot);
    let (mut i1, mut i2, mut i3) = (0_usize, 0_usize, 0_usize);
    for _ in 0..tot {
        let k1 = u1.0.get(i1).copied().unwrap_or(i32::MAX);
        let k2 = u2.0.get(i2).copied().unwrap_or(i32::MAX);
        let k3 = u3.0.get(i3).copied().unwrap_or(i32::MAX);
        if k1 <= k2 && k1 <= k3 {
            c_idx.push(k1);
            c_val.push(u1.1[i1] / n1 as f64);
            i1 += 1;
        } else if k2 <= k1 && k2 <= k3 {
            c_idx.push(k2);
            c_val.push(u2.1[i2] / n2 as f64);
            i2 += 1;
        } else {
            c_idx.push(k3);
            c_val.push(u3.1[i3] / n3 as f64);
            i3 += 1;
        }
    }
    SparseEvents {
        idx: c_idx,
        val: c_val,
    }
}

pub(super) fn extract_model_free(arr: &[usize]) -> ModelFreeFeatures {
    let st = static_tables();
    let len = arr.len();
    let mut z0 = Vec::with_capacity(len);
    let mut cnt = [0.0_f64; DIMENSION];
    for &v in arr {
        let z = v - 1;
        z0.push(z);
        cnt[z] += 1.0;
    }

    let mut ent_tok = 0.0;
    for &c in &cnt {
        if c > 0.0 {
            let p = c / len as f64;
            ent_tok -= p * p.ln();
        }
    }
    ent_tok /= (DIMENSION as f64).ln();

    let mut b16 = Vec::with_capacity(len);
    let mut h16_cnt = [0.0_f64; 16];
    let mut m10_cnt = [0.0_f64; 10];
    let mut ten_cnt = [0.0_f64; 10];
    let mut hun_cnt = [0.0_f64; 4];
    for i in 0..len {
        let v = arr[i];
        let sb = ((z0[i] * 16) / DIMENSION).min(15);
        b16.push(sb);
        h16_cnt[sb] += 1.0;
        m10_cnt[v % 10] += 1.0;
        ten_cnt[(v / 10) % 10] += 1.0;
        hun_cnt[v / 100] += 1.0;
    }
    let h16: [f64; 16] = std::array::from_fn(|i| ((h16_cnt[i] + 0.10) / (len as f64 + 1.6)).sqrt());
    let h_mod10: [f64; 10] =
        std::array::from_fn(|i| ((m10_cnt[i] + 0.10) / (len as f64 + 1.0)).sqrt());
    let h_tens: [f64; 10] =
        std::array::from_fn(|i| ((ten_cnt[i] + 0.10) / (len as f64 + 1.0)).sqrt());
    let h_hund: [f64; 4] =
        std::array::from_fn(|i| ((hun_cnt[i] + 0.10) / (len as f64 + 0.4)).sqrt());

    let seg_edges = [0, len / 4, (2 * len) / 4, (3 * len) / 4, len];
    let mut seg_h16 = Vec::with_capacity(4);
    let mut seg_means = [0.0_f64; 4];
    let mut seg_stds = [0.0_f64; 4];
    for s in 0..4 {
        let sub = &z0[seg_edges[s]..seg_edges[s + 1]];
        if sub.is_empty() {
            seg_h16.push([0.25_f64; 16]);
            seg_means[s] = 0.5;
            seg_stds[s] = 0.28;
        } else {
            let mut sc = [0.0_f64; 16];
            let mut sub_f = Vec::with_capacity(sub.len());
            for &z in sub {
                sc[((z * 16) / DIMENSION).min(15)] += 1.0;
                sub_f.push(z as f64);
            }
            let sh = std::array::from_fn(|b| ((sc[b] + 0.10) / (sub.len() as f64 + 1.6)).sqrt());
            seg_h16.push(sh);
            seg_means[s] = mean_arr(&sub_f) / DIMENSION as f64;
            seg_stds[s] = std_arr(&sub_f) / DIMENSION as f64;
        }
    }

    let n_diff = len.saturating_sub(1);
    let mut diffs = Vec::with_capacity(n_diff);
    let mut adiffs = Vec::with_capacity(n_diff);
    let mut adiffs_scaled = Vec::with_capacity(n_diff);
    let (mut neg_cnt, mut zero_cnt, mut pos_cnt) = (0_usize, 0_usize, 0_usize);
    for i in 0..n_diff {
        let df = arr[i + 1] as isize - arr[i] as isize;
        let dff = df as f64;
        diffs.push(dff);
        let ad = dff.abs();
        adiffs.push(ad);
        adiffs_scaled.push(ad / DIMENSION as f64);
        if df < 0 {
            neg_cnt += 1;
        } else if df == 0 {
            zero_cnt += 1;
        } else {
            pos_cnt += 1;
        }
    }
    let n_step = n_diff.max(1);
    let step_signs = [
        neg_cnt as f64 / n_step as f64,
        zero_cnt as f64 / n_step as f64,
        pos_cnt as f64 / n_step as f64,
    ];
    let d_quant = if n_diff > 0 {
        quantile_linear(&adiffs_scaled, &[0.1, 0.25, 0.5, 0.75, 0.9, 0.98])
    } else {
        vec![0.0_f64; 6]
    };
    let small_steps: Vec<f64> = [1_usize, 2, 3, 5, 10, 20, 50]
        .iter()
        .map(|&k| {
            if n_diff == 0 {
                0.0
            } else {
                let c = adiffs.iter().filter(|&&ad| ad <= k as f64).count();
                c as f64 / n_diff as f64
            }
        })
        .collect();

    let mut markov8 = [0.0_f64; 64];
    if len >= 2 {
        for i in 0..len - 1 {
            let bu = ((z0[i] * 8) / DIMENSION).min(7);
            let bv = ((z0[i + 1] * 8) / DIMENSION).min(7);
            markov8[bu * 8 + bv] += 1.0;
        }
    }
    for slot in &mut markov8 {
        *slot = ((*slot + 0.10) / (n_step as f64 + 6.4)).sqrt();
    }

    let mut mod10_tr = [0.0_f64; 100];
    if len >= 2 {
        for i in 0..len - 1 {
            mod10_tr[(arr[i] % 10) * 10 + (arr[i + 1] % 10)] += 1.0;
        }
    }
    for slot in &mut mod10_tr {
        *slot = ((*slot + 0.05) / (n_step as f64 + 5.0)).sqrt();
    }

    let arr_f: Vec<f64> = arr.iter().map(|&v| v as f64).collect();
    let mean_a = mean_arr(&arr_f);
    let mut zc = Vec::with_capacity(len);
    let mut zc_scaled = Vec::with_capacity(len);
    let mut zc_denom = 1e-9;
    for &af in &arr_f {
        let v = af - mean_a;
        zc.push(v);
        zc_scaled.push(v / DIMENSION as f64);
        zc_denom += v * v;
    }
    let mut acf = [0.0_f64; 8];
    for lag in 1..=8 {
        if len > lag {
            let mut s = 0.0;
            for i in 0..len - lag {
                s += zc[i] * zc[i + lag];
            }
            acf[lag - 1] = s / zc_denom;
        }
    }

    let mut seen: HashMap<usize, usize> = HashMap::with_capacity(len);
    let mut rep_lags = Vec::new();
    let mut first_dup_pos = 1.0;
    let mut found_dup = false;
    for (i, &val) in arr.iter().enumerate() {
        if let Some(prev) = seen.insert(val, i) {
            if !found_dup {
                first_dup_pos = i as f64 / len as f64;
                found_dup = true;
            }
            rep_lags.push(i - prev);
        }
    }
    let n_uniq = seen.len() as f64;
    let uniq_ratio = n_uniq / len as f64;
    let expected_uniq =
        DIMENSION as f64 * (1.0 - ((DIMENSION as f64 - 1.0) / DIMENSION as f64).powi(len as i32));
    let coupon_excess = (n_uniq - expected_uniq) / (len as f64).sqrt().max(1.0);
    let mut lag_hist = vec![0.0_f64; LAG_BINS_EDGE.len() + 1];
    if !rep_lags.is_empty() {
        for &lg in &rep_lags {
            let mut bi = 0;
            for &edge in &LAG_BINS_EDGE {
                if lg >= edge {
                    bi += 1;
                } else {
                    break;
                }
            }
            lag_hist[bi] += 1.0;
        }
        let inv_rl = 1.0 / rep_lags.len() as f64;
        for slot in &mut lag_hist {
            *slot *= inv_rl;
        }
    }

    let u_vals: Vec<f64> = arr
        .iter()
        .map(|&v| (v as f64 - 0.5) / DIMENSION as f64)
        .collect();
    let u_grid: Vec<f64> = (0..19).map(|i| 0.05 * (i + 1) as f64).collect();
    let emp_cdf_q = quantile_linear(&u_vals, &u_grid);
    let emp_cdf: Vec<f64> = (0..19).map(|i| emp_cdf_q[i] - u_grid[i]).collect();

    let spec_bins = periodogram16(&zc_scaled);
    let turn_rate = if diffs.len() >= 2 {
        let mut tc = 0_usize;
        for i in 0..diffs.len() - 1 {
            if diffs[i] * diffs[i + 1] < 0.0 {
                tc += 1;
            }
        }
        tc as f64 / (diffs.len() - 1) as f64
    } else {
        0.5
    };

    let mut fh = Vec::with_capacity(222);
    fh.extend_from_slice(&h16);
    fh.extend_from_slice(&h_mod10);
    fh.extend_from_slice(&h_tens);
    fh.extend_from_slice(&h_hund);
    fh.extend_from_slice(&seg_h16[0]);
    fh.extend_from_slice(&seg_h16[1]);
    fh.extend_from_slice(&seg_means);
    fh.extend_from_slice(&seg_stds);
    fh.extend_from_slice(&step_signs);
    fh.extend_from_slice(&d_quant);
    fh.extend_from_slice(&small_steps);
    fh.extend_from_slice(&markov8);
    fh.extend_from_slice(&acf);
    fh.extend_from_slice(&[
        (len as f64 / 200.0).ln(),
        len as f64 / 400.0,
        uniq_ratio,
        coupon_excess,
        ent_tok,
        first_dup_pos,
        rep_lags.len() as f64 / len as f64,
        turn_rate,
    ]);
    fh.extend_from_slice(&lag_hist);
    fh.extend_from_slice(&emp_cdf);
    fh.extend_from_slice(&spec_bins);

    let order = distinct_order(arr);
    let m = order.len();
    let mut f_pl = vec![0.0_f64; DIMENSION + 28];
    let mut pos = Vec::with_capacity(m);
    let mut order_f = Vec::with_capacity(m);
    for (i, &ord_z) in order.iter().enumerate() {
        pos.push(i as f64);
        order_f.push(ord_z as f64);
        f_pl[ord_z] = (1.0 - i as f64 / m.max(1) as f64) - (0.5 * m as f64 / DIMENSION as f64);
    }
    let mut diff_abs_sum = 0.0;
    let (mut diff_p1, mut diff_m1, mut diff_le5) = (0_usize, 0_usize, 0_usize);
    for i in 0..m.saturating_sub(1) {
        let df = order[i + 1] as isize - order[i] as isize;
        let ad = df.abs();
        diff_abs_sum += ad as f64;
        if df == 1 {
            diff_p1 += 1;
        }
        if df == -1 {
            diff_m1 += 1;
        }
        if ad <= 5 {
            diff_le5 += 1;
        }
    }
    let dim_f = DIMENSION as f64;
    let pl_tail = [
        m as f64 / dim_f,
        (DIMENSION - m) as f64 / dim_f,
        ((m as f64 + 1.0) / 200.0).ln(),
        mean_arr(&order_f) / dim_f - 0.5,
        std_arr(&order_f) / dim_f,
        order_f[0] / dim_f - 0.5,
        order_f[m - 1] / dim_f - 0.5,
        mean_arr(&order_f[..10.min(m)]) / dim_f - 0.5,
        mean_arr(&order_f[..30.min(m)]) / dim_f - 0.5,
        mean_arr(&order_f[m.saturating_sub(30)..]) / dim_f - 0.5,
        if m >= 3 {
            corrcoef_1d(&pos, &order_f)
        } else {
            0.0
        },
        if m >= 2 {
            (diff_abs_sum / (m - 1) as f64) / dim_f
        } else {
            0.0
        },
        if m >= 2 {
            diff_p1 as f64 / (m - 1) as f64
        } else {
            0.0
        },
        if m >= 2 {
            diff_m1 as f64 / (m - 1) as f64
        } else {
            0.0
        },
        if m >= 2 {
            diff_le5 as f64 / (m - 1) as f64
        } else {
            0.0
        },
        st.h_cum[m - 1] / 6.5,
    ];
    f_pl[DIMENSION..DIMENSION + 16].copy_from_slice(&pl_tail);
    for q in 0..12 {
        let lo_q = (q * m) / 12;
        let hi_q = if q < 11 { ((q + 1) * m) / 12 } else { m };
        let sub_o = &order_f[lo_q..hi_q];
        f_pl[DIMENSION + 16 + q] = if sub_o.is_empty() {
            0.0
        } else {
            mean_arr(sub_o) / dim_f - 0.5
        };
    }

    let mut tr32 = vec![0.0_f64; 1024];
    if len >= 2 {
        for i in 0..len - 1 {
            let bu = ((z0[i] * 32) / DIMENSION).min(31);
            let bv = ((z0[i + 1] * 32) / DIMENSION).min(31);
            tr32[bu * 32 + bv] += 1.0;
        }
    }
    let tr32_sub: Vec<f64> = (0..256)
        .map(|i| ((tr32[i * 4] + 0.02) / (n_step as f64 + 1024.0 * 0.02)).sqrt())
        .collect();

    let mut tr16_l2 = [0.0_f64; 256];
    if len >= 3 {
        for i in 0..len - 2 {
            tr16_l2[b16[i] * 16 + b16[i + 2]] += 1.0;
        }
    }
    let den_l2 = len.saturating_sub(2).max(1) as f64 + 256.0 * 0.05;
    let tr16_sub: Vec<f64> = (0..128)
        .map(|i| ((tr16_l2[i * 2] + 0.05) / den_l2).sqrt())
        .collect();
    let cnt_sub: Vec<f64> = (0..23)
        .map(|i| ((cnt[i * 16] + 0.1) / (len as f64 + 35.5)).sqrt())
        .collect();

    let mut f_dyn = Vec::with_capacity(256 + 128 + 100 + 16 + 16 + 23);
    f_dyn.extend_from_slice(&tr32_sub);
    f_dyn.extend_from_slice(&tr16_sub);
    f_dyn.extend_from_slice(&mod10_tr);
    f_dyn.extend_from_slice(&seg_h16[2]);
    f_dyn.extend_from_slice(&seg_h16[3]);
    f_dyn.extend_from_slice(&cnt_sub);

    let fet = extract_sparse_seq_events(arr);
    ModelFreeFeatures {
        fh,
        f_pl,
        f_dyn,
        fet,
    }
}

pub(super) fn extract_freq_and_replag(arr: &[usize]) -> Vec<f64> {
    let len = arr.len();
    let mut c_all = [0.0_f64; DIMENSION];
    for &v in arr {
        c_all[v - 1] += 1.0;
    }
    let denom_all = len as f64 + 0.10 * DIMENSION as f64;
    let h_all: Vec<f64> = c_all
        .iter()
        .map(|&c| ((c + 0.10) / denom_all).sqrt())
        .collect();

    let half = len / 2;
    let mut c1 = [0.0_f64; DIMENSION];
    let mut c2 = [0.0_f64; DIMENSION];
    for &v in &arr[..half] {
        c1[v - 1] += 1.0;
    }
    for &v in &arr[half..] {
        c2[v - 1] += 1.0;
    }
    let d1 = half.max(1) as f64 + 0.05 * DIMENSION as f64;
    let d2 = (len - half).max(1) as f64 + 0.05 * DIMENSION as f64;
    let mut h1 = vec![0.0_f64; DIMENSION];
    let mut h2 = vec![0.0_f64; DIMENSION];
    let mut diff_sq = 0.0;
    for z in 0..DIMENSION {
        h1[z] = ((c1[z] + 0.05) / d1).sqrt();
        h2[z] = ((c2[z] + 0.05) / d2).sqrt();
        let df = h1[z] - h2[z];
        diff_sq += df * df;
    }
    let drift_l2 = diff_sq.sqrt();
    let drift_cos = dot_arr(&h1, &h2) / (norm_arr(&h1) * norm_arr(&h2) + 1e-12);

    let mut mult_hist = [0.0_f64; 7];
    for &c in &c_all {
        let k = c as usize;
        if k >= 6 {
            mult_hist[6] += 1.0;
        } else {
            mult_hist[k] += 1.0;
        }
    }
    for slot in &mut mult_hist {
        *slot /= DIMENSION as f64;
    }

    let mut last_pos: HashMap<usize, usize> = HashMap::with_capacity(len);
    let mut lags = Vec::new();
    let mut imm_rep = 0_usize;
    for (i, &x) in arr.iter().enumerate() {
        if let Some(prev) = last_pos.insert(x, i) {
            let lg = i - prev;
            lags.push(lg);
            if lg <= 3 {
                imm_rep += 1;
            }
        }
    }
    let rep_rate = lags.len() as f64 / len.max(1) as f64;
    let (mean_lag, q_lag) = if lags.is_empty() {
        (1.0, vec![1.0; 5])
    } else {
        let lags_scaled: Vec<f64> = lags.iter().map(|&lg| lg as f64 / len as f64).collect();
        (
            mean_arr(&lags_scaled),
            quantile_linear(&lags_scaled, &[0.1, 0.25, 0.5, 0.75, 0.9]),
        )
    };

    let mut out = Vec::with_capacity(DIMENSION + 7 + 5 + 5);
    out.extend_from_slice(&h_all);
    out.extend_from_slice(&mult_hist);
    out.push(drift_l2);
    out.push(drift_cos);
    out.push(rep_rate);
    out.push(imm_rep as f64 / len.max(1) as f64);
    out.push(mean_lag);
    out.extend_from_slice(&q_lag);
    out
}

pub(super) fn extract_geometry_fast(arr: &[usize]) -> Vec<f64> {
    let st = static_tables();
    let n = arr.len();
    let mut u = Vec::with_capacity(n);
    let mut x = Vec::with_capacity(n);
    let mut cnt = [0.0_f64; DIMENSION];
    for &v in arr {
        let ui = (v as f64 - 0.5) / 355.0;
        u.push(ui);
        x.push(2.0 * ui - 1.0);
        cnt[v - 1] += 1.0;
    }
    let mut avg_rank = [0.0_f64; DIMENSION];
    let mut cum = 0.0;
    for z in 0..DIMENSION {
        cum += cnt[z];
        avg_rank[z] = cum - cnt[z] + 0.5 * (cnt[z] + 1.0);
    }
    let mut r = Vec::with_capacity(n);
    let mut rx = Vec::with_capacity(n);
    for &v in arr {
        let ri = (avg_rank[v - 1] - 0.5) / n as f64;
        r.push(ri);
        rx.push(2.0 * ri - 1.0);
    }

    let mut feats = Vec::with_capacity(436);
    let p_leg = leg_poly_matrix(&x, 16);
    for d in 0..16 {
        let mut s = 0.0;
        for i in 0..n {
            s += p_leg[i * 16 + d];
        }
        feats.push(s / n as f64);
    }
    for k in [1_usize, 2, 3, 4, 6, 8, 12, 16, 24, 32] {
        let (mut sc, mut ss) = (0.0, 0.0);
        let f = 2.0 * std::f64::consts::PI * k as f64;
        for &ui in &u {
            let ang = f * ui;
            sc += ang.cos();
            ss += ang.sin();
        }
        feats.push(sc / n as f64);
        feats.push(ss / n as f64);
    }

    let qs: Vec<f64> = (0..19).map(|i| 0.05 * (i + 1) as f64).collect();
    let uq = quantile_linear(&u, &qs);
    for i in 0..19 {
        feats.push(uq[i] - qs[i]);
    }
    let (mut c_lt05, mut c_gt95, mut c_mid) = (0_usize, 0_usize, 0_usize);
    for &ui in &u {
        if ui < 0.05 {
            c_lt05 += 1;
        }
        if ui > 0.95 {
            c_gt95 += 1;
        }
        if ui > 0.45 && ui < 0.55 {
            c_mid += 1;
        }
    }
    feats.push(mean_arr(&u));
    feats.push(std_arr(&u));
    feats.push(uq[14] - uq[4]);
    feats.push(uq[17] - uq[1]);
    feats.push(c_lt05 as f64 / n as f64);
    feats.push(c_gt95 as f64 / n as f64);
    feats.push(c_mid as f64 / n as f64);
    feats.push((n as f64 / 200.0).ln());

    let arr_f: Vec<f64> = arr.iter().map(|&v| v as f64).collect();
    let mean_af = mean_arr(&arr_f);
    let std_af = std_arr(&arr_f) + 1e-9;
    let mean_r = mean_arr(&r);
    let std_r = std_arr(&r) + 1e-9;
    let z: Vec<f64> = arr_f.iter().map(|&v| (v - mean_af) / std_af).collect();
    let rz: Vec<f64> = r.iter().map(|&ri| (ri - mean_r) / std_r).collect();

    for lag in [1_usize, 2, 3, 4, 5, 6, 8, 10, 12, 16, 24, 32] {
        if n > lag {
            let m = n - lag;
            let (mut zz, mut rzz, mut lr, mut l2r, mut lr2, mut l2r2) =
                (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
            let (mut ad, mut d2, mut d3, mut sgn, mut rlrr) = (0.0, 0.0, 0.0, 0.0, 0.0);
            let (mut lt02, mut lt10) = (0_usize, 0_usize);
            for i in 0..m {
                let j = i + lag;
                let lv = x[i];
                let rv = x[j];
                let dv = u[j] - u[i];
                let adv = dv.abs();
                zz += z[i] * z[j];
                rzz += rz[i] * rz[j];
                lr += lv * rv;
                l2r += lv * lv * rv;
                lr2 += lv * rv * rv;
                l2r2 += lv * lv * rv * rv;
                ad += adv;
                d2 += dv * dv;
                d3 += dv * dv * dv;
                sgn += js_sign(dv);
                if adv < 0.02 {
                    lt02 += 1;
                }
                if adv < 0.10 {
                    lt10 += 1;
                }
                rlrr += rx[i] * rx[j];
            }
            let mf = m as f64;
            feats.extend_from_slice(&[
                zz / mf,
                rzz / mf,
                lr / mf,
                l2r / mf,
                lr2 / mf,
                l2r2 / mf,
                ad / mf,
                d2 / mf,
                d3 / mf,
                sgn / mf,
                lt02 as f64 / mf,
                lt10 as f64 / mf,
                rlrr / mf,
            ]);
        } else {
            feats.resize(feats.len() + 13, 0.0);
        }
    }

    for a in [&x, &rx] {
        for lag in [1_usize, 2] {
            if n > lag {
                let m = n - lag;
                let (mut lr, mut l2r, mut lr2, mut l2r2) = (0.0, 0.0, 0.0, 0.0);
                let (mut ad, mut d2, mut d3, mut sgn) = (0.0, 0.0, 0.0, 0.0);
                let mut lt10 = 0_usize;
                for i in 0..m {
                    let lv = a[i];
                    let rv = a[i + lag];
                    let dv = rv - lv;
                    let adv = dv.abs();
                    lr += lv * rv;
                    l2r += lv * lv * rv;
                    lr2 += lv * rv * rv;
                    l2r2 += lv * lv * rv * rv;
                    ad += adv;
                    d2 += dv * dv;
                    d3 += dv * dv * dv;
                    sgn += js_sign(dv);
                    if adv < 0.1 {
                        lt10 += 1;
                    }
                }
                let mf = m as f64;
                feats.extend_from_slice(&[
                    lr / mf,
                    l2r / mf,
                    lr2 / mf,
                    l2r2 / mf,
                    ad / mf,
                    d2 / mf,
                    d3 / mf,
                    sgn / mf,
                    lt10 as f64 / mf,
                ]);
            } else {
                feats.resize(feats.len() + 9, 0.0);
            }
        }
        for blk in split_chunks(a, 4) {
            if blk.len() >= 2 {
                let mut ad = 0.0;
                let mut pos = 0_usize;
                for i in 0..blk.len() - 1 {
                    let df = blk[i + 1] - blk[i];
                    ad += df.abs();
                    if df > 0.0 {
                        pos += 1;
                    }
                }
                let den = (blk.len() - 1) as f64;
                feats.push(mean_arr(blk));
                feats.push(std_arr(blk));
                feats.push(ad / den);
                feats.push(pos as f64 / den);
            } else {
                feats.extend_from_slice(&[0.0, 0.0, 0.0, 0.0]);
            }
        }
        let bins: Vec<usize> = a
            .iter()
            .map(|&v| (((v + 1.0) * 2.0).floor() as isize).clamp(0, 3) as usize)
            .collect();
        let mut b_cnt = [0.0_f64; 16];
        for i in 0..n - 1 {
            b_cnt[bins[i] * 4 + bins[i + 1]] += 1.0;
        }
        let b_den = n.saturating_sub(1).max(1) as f64;
        for &c in &b_cnt {
            feats.push(c / b_den);
        }
    }

    if n >= 4 {
        let n3 = n - 2;
        let mut c3_cnt = [0_usize; 27];
        let mut tie3 = 0_usize;
        for t in 0..n3 {
            let vals3 = [arr[t], arr[t + 1], arr[t + 2]];
            if vals3[0] == vals3[1] || vals3[1] == vals3[2] || vals3[0] == vals3[2] {
                tie3 += 1;
            }
            let mut idx3 = [0_usize, 1, 2];
            idx3.sort_by(|&i, &j| vals3[i].cmp(&vals3[j]).then(i.cmp(&j)));
            c3_cnt[idx3[0] * 9 + idx3[1] * 3 + idx3[2]] += 1;
        }
        for p in &st.perms3 {
            feats.push(c3_cnt[p[0] * 9 + p[1] * 3 + p[2]] as f64 / n3 as f64);
        }
        feats.push(tie3 as f64 / n3 as f64);

        let n4 = n - 3;
        let mut c4_cnt = [0_usize; 256];
        let mut tie4 = 0_usize;
        for t in 0..n4 {
            let vals4 = [arr[t], arr[t + 1], arr[t + 2], arr[t + 3]];
            if vals4[0] == vals4[1]
                || vals4[0] == vals4[2]
                || vals4[0] == vals4[3]
                || vals4[1] == vals4[2]
                || vals4[1] == vals4[3]
                || vals4[2] == vals4[3]
            {
                tie4 += 1;
            }
            let mut idx4 = [0_usize, 1, 2, 3];
            idx4.sort_by(|&i, &j| vals4[i].cmp(&vals4[j]).then(i.cmp(&j)));
            c4_cnt[idx4[0] * 64 + idx4[1] * 16 + idx4[2] * 4 + idx4[3]] += 1;
        }
        for p in &st.perms4 {
            feats.push(c4_cnt[p[0] * 64 + p[1] * 16 + p[2] * 4 + p[3]] as f64 / n4 as f64);
        }
        feats.push(tie4 as f64 / n4 as f64);
    } else {
        feats.resize(feats.len() + 32, 0.0);
    }

    let dig_unit: Vec<isize> = arr.iter().map(|&v| (v % 10) as isize).collect();
    let dig_ten: Vec<isize> = arr.iter().map(|&v| ((v / 10) % 10) as isize).collect();
    for dig in [&dig_unit, &dig_ten] {
        for lag in [1_usize, 2, 4, 8] {
            if n > lag {
                let m = n - lag;
                let mut bc = [0.0_f64; 10];
                for i in 0..m {
                    let d = (dig[i + lag] - dig[i]).rem_euclid(10) as usize;
                    bc[d] += 1.0;
                }
                for &c in &bc {
                    feats.push(c / m as f64);
                }
            } else {
                feats.resize(feats.len() + 10, 0.1);
            }
        }
    }

    if n >= 3 {
        let m = n - 2;
        let (mut s_prod, mut s_adiff, mut s_asum, mut s_asub) = (0.0, 0.0, 0.0, 0.0);
        let mut s_sgn_neq = 0_usize;
        for i in 0..m {
            let dz0 = z[i + 1] - z[i];
            let dz1 = z[i + 2] - z[i + 1];
            s_prod += dz0 * dz1;
            s_adiff += dz0.abs() - dz1.abs();
            if js_sign(dz0) != js_sign(dz1) {
                s_sgn_neq += 1;
            }
            s_asum += (dz1 + dz0).abs();
            s_asub += (dz1 - dz0).abs();
        }
        let mf = m as f64;
        feats.extend_from_slice(&[
            s_prod / mf,
            s_adiff / mf,
            s_sgn_neq as f64 / mf,
            s_asum / mf,
            s_asub / mf,
        ]);
    } else {
        feats.extend_from_slice(&[0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    feats
}

fn root_hist(vals: &[usize], sz: usize) -> Vec<f64> {
    let mut c = vec![0.5_f64; sz];
    for &v in vals {
        c[v] += 1.0;
    }
    let tot = vals.len() as f64 + 0.5 * sz as f64;
    for slot in &mut c {
        *slot = (*slot / tot).sqrt();
    }
    c
}

pub(super) fn extract_markov_1497(arr: &[usize]) -> Vec<f64> {
    let len = arr.len();
    let z0: Vec<usize> = arr.iter().map(|&v| v - 1).collect();
    let bins: Vec<usize> = z0.iter().map(|&z| (z * 16) / DIMENSION).collect();
    let digs: Vec<usize> = arr.iter().map(|&v| v % 10).collect();

    let mut out = Vec::with_capacity(1497);
    out.extend(root_hist(&z0, DIMENSION));
    for ch in split_chunks(&bins, 4) {
        out.extend(root_hist(ch, 16));
    }
    out.extend(root_hist(&digs, 10));
    for lag in [1_usize, 2, 4] {
        if len > lag {
            let m = len - lag;
            let mut b2 = Vec::with_capacity(m);
            let mut d2 = Vec::with_capacity(m);
            for i in 0..m {
                b2.push(16 * bins[i] + bins[i + lag]);
                d2.push(10 * digs[i] + digs[i + lag]);
            }
            out.extend(root_hist(&b2, 256));
            out.extend(root_hist(&d2, 100));
        } else {
            out.resize(out.len() + 256, 1.0 / 16.0);
            out.resize(out.len() + 100, 0.1);
        }
    }
    out
}

pub(super) fn extract_chunk_1065(arr: &[usize]) -> Vec<f64> {
    let z0: Vec<usize> = arr.iter().map(|&v| v - 1).collect();
    let chunks = split_chunks(&z0, 3);
    let a = root_hist(chunks[0], DIMENSION);
    let b = root_hist(chunks[1], DIMENSION);
    let c = root_hist(chunks[2], DIMENSION);
    let mut out = vec![0.0_f64; DIMENSION * 3];
    let s3 = 1.0 / 3.0_f64.sqrt();
    let s2 = 1.0 / 2.0_f64.sqrt();
    let s6 = 1.0 / 6.0_f64.sqrt();
    for i in 0..DIMENSION {
        out[i] = (a[i] + b[i] + c[i]) * s3;
        out[DIMENSION + i] = (a[i] - c[i]) * s2;
        out[2 * DIMENSION + i] = (a[i] - 2.0 * b[i] + c[i]) * s6;
    }
    out
}

pub(super) fn extract_ar_fisher(
    arr: &[usize],
    beta0: &[f64],
    alpha0: &[f64],
    m_base: &[f64],
) -> Vec<f64> {
    let st = static_tables();
    let len = arr.len();
    let z0: Vec<usize> = arr.iter().map(|&v| v - 1).collect();

    let mut occ_cur = [0_usize; DIMENSION];
    let mut last_seen = [-10_000_isize; DIMENSION];
    let mut occ_c = vec![0_usize; len * DIMENSION];
    let mut lag_b = vec![0_usize; len * DIMENSION];

    for (t, &zt) in z0.iter().enumerate() {
        let ro = t * DIMENSION;
        for c in 0..DIMENSION {
            occ_c[ro + c] = occ_cur[c].min(2);
            let lg = (t as isize - last_seen[c]).clamp(0, 51) as usize;
            lag_b[ro + c] = st.lag_lut[lg];
        }
        occ_cur[zt] += 1;
        last_seen[zt] = t as isize;
    }

    let a_hi = &alpha0[11..];
    let lag_w_lut = [0.0, a_hi[0], a_hi[1], a_hi[2], a_hi[3], a_hi[4], a_hi[5]];
    let occ_w_lut = [0.0, a_hi[6], a_hi[6] + a_hi[7]];
    let a_ap = a_hi[8];

    let mut p_mat = vec![0.0_f64; len * DIMENSION];
    let mut c_pad = vec![0.0_f64; len * (DIMENSION + 1)];
    let mut surprisal = vec![0.0_f64; len];
    let mut step_ent = vec![0.0_f64; len];
    let mut u_mid = vec![0.0_f64; len];
    let mut x_pit = vec![0.0_f64; len];

    let mut ap_lo = Vec::new();
    let mut ap_hi = Vec::new();
    if len >= 3 {
        ap_lo.reserve(len - 2);
        ap_hi.reserve(len - 2);
        for t in 2..len {
            let targ = 2 * z0[t - 1] as isize - z0[t - 2] as isize;
            ap_lo.push((targ - 2).clamp(0, 355) as usize);
            ap_hi.push((targ + 3).clamp(0, 355) as usize);
        }
    }

    let mut row_logits = [0.0_f64; DIMENSION];
    for t in 0..len {
        let ro = t * DIMENSION;
        let prev_off = if t > 0 { z0[t - 1] * DIMENSION } else { 0 };
        for c in 0..DIMENSION {
            let base = if t == 0 {
                beta0[c]
            } else {
                m_base[prev_off + c]
            };
            row_logits[c] = lag_w_lut[lag_b[ro + c]] + occ_w_lut[occ_c[ro + c]] + base;
        }
        if t >= 2 && a_ap != 0.0 {
            let targ = 2 * z0[t - 1] as isize - z0[t - 2] as isize;
            let lo_c = (targ - 2).clamp(0, 355) as usize;
            let hi_c = (targ + 3).clamp(0, 355) as usize;
            for logit in &mut row_logits[lo_c..hi_c] {
                *logit += a_ap;
            }
        }
        let lse = logsumexp_1d(&row_logits);
        let mut ent = 0.0;
        let mut cs = 0.0;
        let co = t * (DIMENSION + 1);
        c_pad[co] = 0.0;
        for c in 0..DIMENSION {
            let pv = (row_logits[c] - lse).exp();
            p_mat[ro + c] = pv;
            cs += pv;
            c_pad[co + c + 1] = cs;
            ent -= pv * pv.max(1e-12).ln();
        }
        let zt = z0[t];
        let p_ch = p_mat[ro + zt];
        surprisal[t] = -p_ch.max(1e-12).ln();
        step_ent[t] = ent;
        let um = c_pad[co + zt + 1] - 0.5 * p_ch;
        u_mid[t] = um;
        x_pit[t] = 2.0 * um - 1.0;
    }

    let rsum = |t: usize, lo_idx: isize, hi_idx: isize| -> f64 {
        let lo_c = lo_idx.clamp(0, 355) as usize;
        let hi_c = hi_idx.clamp(0, 355) as usize;
        let co = t * (DIMENSION + 1);
        (c_pad[co + hi_c] - c_pad[co + lo_c]).max(0.0)
    };

    let mut obs_d = vec![0.0_f64; len * 20];
    let mut exp_d = vec![0.0_f64; len * 20];
    let mut var_d = vec![0.0_f64; len * 20];

    for t in 0..len {
        let ro = t * DIMENSION;
        let doff = t * 20;
        let zt = z0[t];

        if t >= 1 {
            let u = z0[t - 1];
            let bo = (u * DIMENSION + zt) * 11;
            obs_d[doff..doff + 11].copy_from_slice(&st.markov_b[bo..bo + 11]);

            let ui = u as isize;
            exp_d[doff] = p_mat[ro + u];
            exp_d[doff + 1] = rsum(t, ui - 1, ui) + rsum(t, ui + 1, ui + 2);
            exp_d[doff + 2] = rsum(t, ui - 2, ui - 1) + rsum(t, ui + 2, ui + 3);
            exp_d[doff + 3] = rsum(t, ui - 5, ui - 2) + rsum(t, ui + 3, ui + 6);
            exp_d[doff + 4] = rsum(t, ui - 12, ui - 5) + rsum(t, ui + 6, ui + 13);
            exp_d[doff + 5] = rsum(t, ui - 30, ui - 12) + rsum(t, ui + 13, ui + 31);

            let mut e_dist = 0.0;
            let mut e_dist2 = 0.0;
            let mut pm10 = [0.0_f64; 10];
            let mut pd100 = [0.0_f64; 4];
            let u_off = u * DIMENSION;
            for c in 0..DIMENSION {
                let pv = p_mat[ro + c];
                e_dist += pv * st.dist_mat[u_off + c];
                e_dist2 += pv * st.dist_sq_mat[u_off + c];
                pm10[c % 10] += pv;
                pd100[c / 100] += pv;
            }
            exp_d[doff + 6] = e_dist;
            exp_d[doff + 7] = rsum(t, ui + 1, 355);
            exp_d[doff + 8] = pm10[u % 10];
            exp_d[doff + 9] = pm10[(u + 1) % 10];
            exp_d[doff + 10] = pd100[u / 100];

            for k in 0..11 {
                let em = exp_d[doff + k];
                let em2 = if k == 6 { e_dist2 } else { em };
                var_d[doff + k] = (em2 - em * em).max(0.0);
            }
        }

        let lb_ch = lag_b[ro + zt];
        let oc_ch = occ_c[ro + zt];
        for b_id in 1..=6 {
            obs_d[doff + 10 + b_id] = if lb_ch == b_id { 1.0 } else { 0.0 };
        }
        obs_d[doff + 17] = if oc_ch >= 1 { 1.0 } else { 0.0 };
        obs_d[doff + 18] = if oc_ch >= 2 { 1.0 } else { 0.0 };

        let mut lag_grid = [0.0_f64; 7];
        let mut occ_grid = [0.0_f64; 3];
        for c in 0..DIMENSION {
            let pv = p_mat[ro + c];
            lag_grid[lag_b[ro + c]] += pv;
            occ_grid[occ_c[ro + c]] += pv;
        }
        for b_id in 1..=6 {
            exp_d[doff + 10 + b_id] = lag_grid[b_id];
        }
        exp_d[doff + 17] = occ_grid[1] + occ_grid[2];
        exp_d[doff + 18] = occ_grid[2];

        if t >= 2 {
            let lo_a = ap_lo[t - 2];
            let hi_a = ap_hi[t - 2];
            obs_d[doff + 19] = if zt >= lo_a && zt < hi_a { 1.0 } else { 0.0 };
            let co = t * (DIMENSION + 1);
            exp_d[doff + 19] = c_pad[co + hi_a] - c_pad[co + lo_a];
        }
        for k in 11..20 {
            let eh = exp_d[doff + k];
            var_d[doff + k] = (eh * (1.0 - eh)).max(0.0);
        }
    }

    let mut out = vec![0.0_f64; DIMENSION * 3 + 20 * 3 + 23];
    let mut out_pos = 0;
    let mut dyn_parts = Vec::with_capacity(3);
    for tau in [32.0_f64, 128.0, 1e10] {
        let mut w = vec![0.0_f64; len];
        let mut w2 = vec![0.0_f64; len];
        for t in 0..len {
            let wt = (-(t as f64) / tau).exp();
            w[t] = wt;
            w2[t] = wt * wt;
        }
        let mut obs_tw = [0.0_f64; DIMENSION];
        let mut exp_tw = [0.0_f64; DIMENSION];
        let mut var_tw = [0.0_f64; DIMENSION];
        for t in 0..len {
            let wt = w[t];
            let w2t = w2[t];
            obs_tw[z0[t]] += wt;
            let ro = t * DIMENSION;
            for c in 0..DIMENSION {
                let pv = p_mat[ro + c];
                exp_tw[c] += wt * pv;
                var_tw[c] += w2t * pv * (1.0 - pv);
            }
        }
        for c in 0..DIMENSION {
            out[out_pos] = (obs_tw[c] - exp_tw[c]) / (var_tw[c] + 0.10).sqrt();
            out_pos += 1;
        }

        let mut dyn_vec = [0.0_f64; 20];
        for (k, dv) in dyn_vec.iter_mut().enumerate() {
            let mut r_sum = 0.0;
            let mut v_sum = 0.0;
            for t in 0..len {
                let idx = t * 20 + k;
                r_sum += w[t] * (obs_d[idx] - exp_d[idx]);
                v_sum += w2[t] * var_d[idx];
            }
            *dv = r_sum / (v_sum + 0.05).sqrt();
        }
        dyn_parts.push(dyn_vec);
    }
    for dv in dyn_parts {
        out[out_pos..out_pos + 20].copy_from_slice(&dv);
        out_pos += 20;
    }

    let s_mean = mean_arr(&surprisal);
    let s_std = std_arr(&surprisal);
    let s_q = quantile_linear(&surprisal, &[0.1, 0.25, 0.5, 0.75, 0.9]);
    let s_tail: [f64; 4] = std::array::from_fn(|i| {
        let thr = 4.5 + i as f64;
        surprisal.iter().filter(|&&s| s > thr).count() as f64 / len as f64
    });

    let mut s_minus_e = Vec::with_capacity(len);
    let (mut p1, mut p2, mut p3, mut p4) = (0.0, 0.0, 0.0, 0.0);
    let (mut u_lt05, mut u_gt95) = (0_usize, 0_usize);
    for t in 0..len {
        s_minus_e.push(surprisal[t] - step_ent[t]);
        let xp = x_pit[t];
        let xp2 = xp * xp;
        p1 += xp;
        p2 += 0.5 * (3.0 * xp2 - 1.0);
        p3 += 0.5 * (5.0 * xp2 * xp - 3.0 * xp);
        p4 += 0.125 * (35.0 * xp2 * xp2 - 30.0 * xp2 + 3.0);
        if u_mid[t] < 0.05 {
            u_lt05 += 1;
        }
        if u_mid[t] > 0.95 {
            u_gt95 += 1;
        }
    }
    let len_f = len as f64;
    let tail_stats = [
        s_mean,
        s_std,
        s_q[0],
        s_q[1],
        s_q[2],
        s_q[3],
        s_q[4],
        s_tail[0],
        s_tail[1],
        s_tail[2],
        s_tail[3],
        mean_arr(&step_ent),
        std_arr(&step_ent),
        mean_arr(&s_minus_e),
        p1 / len_f,
        p2 / len_f,
        p3 / len_f,
        p4 / len_f,
        u_lt05 as f64 / len_f,
        u_gt95 as f64 / len_f,
        if len >= 4 && s_std > 1e-8 {
            corrcoef_1d(&surprisal[..len - 1], &surprisal[1..])
        } else {
            0.0
        },
        if len >= 4 && std_arr(&x_pit) > 1e-8 {
            corrcoef_1d(&x_pit[..len - 1], &x_pit[1..])
        } else {
            0.0
        },
        (len_f / 300.0).ln(),
    ];
    out[out_pos..out_pos + 23].copy_from_slice(&tail_stats);
    out
}

pub(super) fn score_pl_rank_one_portable(
    coefs: &[f64],
    m: usize,
    shared: &[f64],
    order: &[usize],
) -> (Vec<f64>, f64) {
    let mut unobs = [true; DIMENSION];
    for &z in order {
        unobs[z] = false;
    }
    let any_unobs = unobs.iter().any(|&u| u);

    let n_rows = m + 1;
    let n_o = order.len();
    let mut sc = vec![0.0_f64; n_rows];

    for (r, slot) in sc.iter_mut().enumerate() {
        let row = if r < m {
            &coefs[r * DIMENSION..(r + 1) * DIMENSION]
        } else {
            shared
        };
        let mut outside = f64::NEG_INFINITY;
        if any_unobs {
            let mut mx = f64::NEG_INFINITY;
            for z in 0..DIMENSION {
                if unobs[z] && row[z] > mx {
                    mx = row[z];
                }
            }
            let mut s = 0.0;
            for z in 0..DIMENSION {
                if unobs[z] {
                    s += (row[z] - mx).exp();
                }
            }
            outside = mx + s.ln();
        }
        let mut suf = row[order[n_o - 1]];
        let mut loss_sum = logaddexp(suf, outside) - suf;
        for t in (0..n_o - 1).rev() {
            let ch = row[order[t]];
            suf = logaddexp(suf, ch);
            loss_sum += logaddexp(suf, outside) - ch;
        }
        *slot = -(loss_sum / n_o as f64);
    }
    let pop = sc[m];
    sc.truncate(m);
    (sc, pop)
}
