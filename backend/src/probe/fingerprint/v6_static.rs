//! ModelTrace v6 静态查找表与基础数学工具
//!
//! 对应上游 `static/fingerprint-core.js` 第 1–65、138–377、422–525 行。
//! `StaticTables` 通过 `OnceLock` 惰性构建，仅在首次执行 v6 推理时分配内存。

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::f64::consts::PI;
use std::sync::OnceLock;

use super::DIMENSION;
use super::bank::V6Bank;

pub(super) const GAMMA_COND_VMF: f64 = 0.38;
pub(super) const VMF_WEIGHTS_6: [f64; 6] = [0.22, 0.15, 0.15, 0.15, 0.16, 0.17];
pub(super) const U_UNIFORM_WEIGHT: f64 = 0.20;
pub(super) const U_SIBLING_WEIGHT: f64 = 0.80;
pub(super) const ALPHA_SIBLING: f64 = 0.65;
pub(super) const SIBLING_CLIP: f64 = 6.0;
pub(super) const RES_SCALES: [f64; 3] = [16.0, 64.0, 1e10];
pub(super) const LAG_BINS_EDGE: [usize; 10] = [1, 2, 4, 8, 16, 32, 64, 128, 256, 400];

pub(super) const ACCEPT_TAU_ABS: f64 = 0.46;
pub(super) const ACCEPT_DOM_RIVAL: f64 = 1.65;
pub(super) const ACCEPT_DOM_U: f64 = 1.40;

pub(super) struct StaticTables {
    pub(super) stable_cdf_cols: [usize; 162],
    pub(super) subliminal_cols: [usize; 124],
    pub(super) macro_cols: [usize; 101],
    pub(super) res_basis: Vec<f64>,
    pub(super) marg_basis: Vec<f64>,
    pub(super) cdf_perms: [[usize; DIMENSION]; 3],
    pub(super) inv_cdf_perms: [[usize; DIMENSION]; 3],
    pub(super) jump_order: Vec<u16>,
    pub(super) inv_jump_order: Vec<u16>,
    pub(super) markov_b: Vec<f64>,
    pub(super) dist_mat: Vec<f64>,
    pub(super) dist_sq_mat: Vec<f64>,
    pub(super) lag_lut: [usize; 52],
    pub(super) h_cum: [f64; DIMENSION],
    pub(super) perms3: Vec<[usize; 3]>,
    pub(super) perms4: Vec<[usize; 4]>,
    pub(super) is_prime: [f64; DIMENSION],
    pub(super) hund: [usize; DIMENSION],
    pub(super) ten: [usize; DIMENSION],
    pub(super) unit: [usize; DIMENSION],
    pub(super) dlen: [usize; DIMENSION],
    pub(super) dsum: [usize; DIMENSION],
    pub(super) is_repdigit: [f64; DIMENSION],
    pub(super) is_palin: [f64; DIMENSION],
    pub(super) is_asc: [f64; DIMENSION],
    pub(super) is_desc: [f64; DIMENSION],
    pub(super) step_lut: [usize; 709],
    pub(super) prox_lo: [[usize; DIMENSION]; 5],
    pub(super) prox_hi: [[usize; DIMENSION]; 5],
}

static STATIC: OnceLock<StaticTables> = OnceLock::new();

pub(super) fn static_tables() -> &'static StaticTables {
    STATIC.get_or_init(build_static_tables)
}

impl V6Bank {
    pub(super) fn ar_m_base(&self) -> &[f64] {
        self.ar_m_base.get_or_init(|| {
            let markov_b = &static_tables().markov_b;
            let mut out = vec![0.0; DIMENSION * DIMENSION];
            for u in 0..DIMENSION {
                for v in 0..DIMENSION {
                    let bo = (u * DIMENSION + v) * 11;
                    let mut s = self.ar_b0[v];
                    for k in 0..11 {
                        s += markov_b[bo + k] * self.ar_a0[k];
                    }
                    out[u * DIMENSION + v] = s;
                }
            }
            out
        })
    }
}

pub(super) fn leg_poly_matrix(x: &[f64], max_deg: usize) -> Vec<f64> {
    let n = x.len();
    let mut out = vec![0.0; n * max_deg];
    let mut p_km1 = vec![1.0; n];
    let mut p_k = vec![0.0; n];
    for i in 0..n {
        p_k[i] = x[i];
        if max_deg >= 1 {
            out[i * max_deg] = x[i];
        }
    }
    for k in 1..max_deg {
        let kf = k as f64;
        let c1 = 2.0 * kf + 1.0;
        let inv_kp1 = 1.0 / (kf + 1.0);
        for i in 0..n {
            let p_kp1 = (c1 * x[i] * p_k[i] - kf * p_km1[i]) * inv_kp1;
            out[i * max_deg + k] = p_kp1;
            p_km1[i] = p_k[i];
            p_k[i] = p_kp1;
        }
    }
    out
}

fn build_col_subsets() -> ([usize; 162], [usize; 124], [usize; 101]) {
    let mut stable = [0_usize; 162];
    let mut sp = 0;
    for (lo, hi) in [(0, 64), (86, 154), (195, 225)] {
        for c in lo..hi {
            stable[sp] = c;
            sp += 1;
        }
    }

    let mut sub = [0_usize; 124];
    let mut sb = 0;
    let mut in_sub = [false; 225];
    for (lo, hi) in [
        (0, 12),
        (22, 44),
        (54, 64),
        (86, 96),
        (96, 104),
        (113, 125),
        (125, 133),
        (142, 154),
        (195, 225),
    ] {
        for (c, slot) in in_sub.iter_mut().enumerate().take(hi).skip(lo) {
            sub[sb] = c;
            sb += 1;
            *slot = true;
        }
    }

    let mut mac = [0_usize; 101];
    let mut mp = 0;
    for (c, &is_sub) in in_sub.iter().enumerate() {
        if !is_sub {
            mac[mp] = c;
            mp += 1;
        }
    }
    (stable, sub, mac)
}

fn make_lex_perms3() -> Vec<[usize; 3]> {
    let mut out = Vec::with_capacity(6);
    for a in 0..3 {
        for b in 0..3 {
            if b == a {
                continue;
            }
            for c in 0..3 {
                if c != a && c != b {
                    out.push([a, b, c]);
                }
            }
        }
    }
    out
}

fn make_lex_perms4() -> Vec<[usize; 4]> {
    let mut out = Vec::with_capacity(24);
    for a in 0..4 {
        for b in 0..4 {
            if b == a {
                continue;
            }
            for c in 0..4 {
                if c == a || c == b {
                    continue;
                }
                for d in 0..4 {
                    if d != a && d != b && d != c {
                        out.push([a, b, c, d]);
                    }
                }
            }
        }
    }
    out
}

fn build_static_tables() -> StaticTables {
    let (stable_cdf_cols, subliminal_cols, macro_cols) = build_col_subsets();

    let mut coord = [0.0_f64; DIMENSION];
    let mut x_grid = [0.0_f64; DIMENSION];
    let mut hund_grid = [0.0_f64; DIMENSION];
    for i in 0..DIMENSION {
        let v = (i + 1) as f64;
        coord[i] = 2.0 * (v - 0.5) / 355.0 - 1.0;
        x_grid[i] = 2.0 * (v - 1.0) / 354.0 - 1.0;
        hund_grid[i] = 2.0 * ((i + 1) / 100) as f64 / 3.0 - 1.0;
    }

    let leg12 = leg_poly_matrix(&coord, 12);
    let mut res_basis = vec![0.0_f64; DIMENSION * 32];
    for i in 0..DIMENSION {
        let v = i + 1;
        let off = i * 32;
        res_basis[off..off + 12].copy_from_slice(&leg12[i * 12..(i + 1) * 12]);
        res_basis[off + 12 + (v % 10)] = 1.0;
        res_basis[off + 22 + ((v / 10) % 10)] = 1.0;
    }

    let leg8 = leg_poly_matrix(&x_grid, 8);
    let leg_h3 = leg_poly_matrix(&hund_grid, 3);
    let mut marg_basis = vec![0.0_f64; DIMENSION * 29];
    for i in 0..DIMENSION {
        let v = i + 1;
        let u = (v % 10) as f64;
        let t = ((v / 10) % 10) as f64;
        let off = i * 29;
        let mut p = 0;
        for k in 0..8 {
            marg_basis[off + p] = leg8[i * 8 + k];
            p += 1;
        }
        for k in 1..=5 {
            marg_basis[off + p] = (2.0 * PI * k as f64 * u / 10.0).cos();
            p += 1;
        }
        for k in 1..=4 {
            marg_basis[off + p] = (2.0 * PI * k as f64 * u / 10.0).sin();
            p += 1;
        }
        for k in 1..=5 {
            marg_basis[off + p] = (2.0 * PI * k as f64 * t / 10.0).cos();
            p += 1;
        }
        for k in 1..=4 {
            marg_basis[off + p] = (2.0 * PI * k as f64 * t / 10.0).sin();
            p += 1;
        }
        for k in 0..3 {
            marg_basis[off + p] = leg_h3[i * 3 + k];
            p += 1;
        }
    }

    let base_idx: [usize; DIMENSION] = std::array::from_fn(|i| i);
    let mut p1 = base_idx;
    p1.sort_by_key(|&a| ((a + 1) % 10) * 1000 + a);
    let mut p2 = base_idx;
    p2.sort_by_key(|&a| (((a + 1) / 10) % 10) * 1000 + a);
    let cdf_perms = [base_idx, p1, p2];
    let mut inv_cdf_perms = [[0_usize; DIMENSION]; 3];
    for pi in 0..3 {
        for i in 0..DIMENSION {
            inv_cdf_perms[pi][cdf_perms[pi][i]] = i;
        }
    }

    let mut jump_order = vec![0_u16; DIMENSION * DIMENSION];
    let mut inv_jump_order = vec![0_u16; DIMENSION * DIMENSION];
    for pv in 0..DIMENSION {
        let mut jo = base_idx;
        jo.sort_by_key(|&a| a.abs_diff(pv) * 1000 + a);
        let row_off = pv * DIMENSION;
        for (j, &val) in jo.iter().enumerate() {
            jump_order[row_off + j] = val as u16;
            inv_jump_order[row_off + val] = j as u16;
        }
    }

    let mut markov_b = vec![0.0_f64; DIMENSION * DIMENSION * 11];
    let mut dist_mat = vec![0.0_f64; DIMENSION * DIMENSION];
    let mut dist_sq_mat = vec![0.0_f64; DIMENSION * DIMENSION];
    for u in 0..DIMENSION {
        for v in 0..DIMENSION {
            let d = v.abs_diff(u);
            let dn = d as f64 / 355.0;
            let uv = u * DIMENSION + v;
            dist_mat[uv] = dn;
            dist_sq_mat[uv] = dn * dn;
            let bo = uv * 11;
            markov_b[bo] = if d == 0 { 1.0 } else { 0.0 };
            markov_b[bo + 1] = if d == 1 { 1.0 } else { 0.0 };
            markov_b[bo + 2] = if d == 2 { 1.0 } else { 0.0 };
            markov_b[bo + 3] = if (3..=5).contains(&d) { 1.0 } else { 0.0 };
            markov_b[bo + 4] = if (6..=12).contains(&d) { 1.0 } else { 0.0 };
            markov_b[bo + 5] = if (13..=30).contains(&d) { 1.0 } else { 0.0 };
            markov_b[bo + 6] = dn;
            markov_b[bo + 7] = if v > u { 1.0 } else { 0.0 };
            markov_b[bo + 8] = if (v % 10) == (u % 10) { 1.0 } else { 0.0 };
            markov_b[bo + 9] = if (v % 10) == ((u + 1) % 10) { 1.0 } else { 0.0 };
            markov_b[bo + 10] = if (v / 100) == (u / 100) { 1.0 } else { 0.0 };
        }
    }

    let mut lag_lut = [0_usize; 52];
    lag_lut[2] = 1;
    lag_lut[3] = 2;
    for slot in &mut lag_lut[4..7] {
        *slot = 3;
    }
    for slot in &mut lag_lut[7..13] {
        *slot = 4;
    }
    for slot in &mut lag_lut[13..25] {
        *slot = 5;
    }
    for slot in &mut lag_lut[25..51] {
        *slot = 6;
    }

    let mut h_cum = [0.0_f64; DIMENSION];
    let mut hs = 0.0;
    for (i, slot) in h_cum.iter_mut().enumerate() {
        hs += 1.0 / (355.0 - i as f64);
        *slot = hs;
    }

    let mut is_prime = [1.0_f64; DIMENSION];
    is_prime[0] = 0.0;
    for v in 2..=DIMENSION {
        let mut d = 2;
        while d * d <= v {
            if v % d == 0 {
                is_prime[v - 1] = 0.0;
                break;
            }
            d += 1;
        }
    }

    let mut hund = [0_usize; DIMENSION];
    let mut ten = [0_usize; DIMENSION];
    let mut unit = [0_usize; DIMENSION];
    let mut dlen = [0_usize; DIMENSION];
    let mut dsum = [0_usize; DIMENSION];
    let mut is_repdigit = [0.0_f64; DIMENSION];
    let mut is_palin = [0.0_f64; DIMENSION];
    let mut is_asc = [0.0_f64; DIMENSION];
    let mut is_desc = [0.0_f64; DIMENSION];
    for i in 0..DIMENSION {
        let v = i + 1;
        hund[i] = v / 100;
        ten[i] = (v / 10) % 10;
        unit[i] = v % 10;
        dlen[i] = usize::from(v >= 10) + usize::from(v >= 100);
        dsum[i] = hund[i] + ten[i] + unit[i];
        let s = v.to_string();
        let b = s.as_bytes();
        if b.len() >= 2 {
            if b.iter().all(|&ch| ch == b[0]) {
                is_repdigit[i] = 1.0;
            }
            let mut pal = true;
            let mut asc = true;
            let mut desc = true;
            for k in 0..b.len() - 1 {
                if b[k] != b[b.len() - 1 - k] {
                    pal = false;
                }
                if b[k] >= b[k + 1] {
                    asc = false;
                }
                if b[k] <= b[k + 1] {
                    desc = false;
                }
            }
            if pal {
                is_palin[i] = 1.0;
            }
            if asc {
                is_asc[i] = 1.0;
            }
            if desc {
                is_desc[i] = 1.0;
            }
        }
    }

    let step_edges: [i32; 27] = [
        -200, -135, -90, -60, -40, -26, -17, -11, -7, -4, -3, -2, -1, 0, 1, 2, 3, 5, 8, 12, 18, 27,
        41, 61, 91, 136, 201,
    ];
    let mut step_lut = [0_usize; 709];
    for d in -354_i32..=354_i32 {
        let mut b = 0;
        while b < step_edges.len() && step_edges[b] <= d {
            b += 1;
        }
        step_lut[(d + 354) as usize] = b;
    }

    let prox_rads = [1_usize, 2, 5, 12, 25];
    let mut prox_lo = [[0_usize; DIMENSION]; 5];
    let mut prox_hi = [[0_usize; DIMENSION]; 5];
    for (ri, &rad) in prox_rads.iter().enumerate() {
        for z in 0..DIMENSION {
            prox_lo[ri][z] = z.saturating_sub(rad);
            prox_hi[ri][z] = (z + rad + 1).min(DIMENSION);
        }
    }

    StaticTables {
        stable_cdf_cols,
        subliminal_cols,
        macro_cols,
        res_basis,
        marg_basis,
        cdf_perms,
        inv_cdf_perms,
        jump_order,
        inv_jump_order,
        markov_b,
        dist_mat,
        dist_sq_mat,
        lag_lut,
        h_cum,
        perms3: make_lex_perms3(),
        perms4: make_lex_perms4(),
        is_prime,
        hund,
        ten,
        unit,
        dlen,
        dsum,
        is_repdigit,
        is_palin,
        is_asc,
        is_desc,
        step_lut,
        prox_lo,
        prox_hi,
    }
}

/// 与 JS `Math.sign` 一致：`0.0` 返回 `0.0`（Rust `f64::signum` 会返回 `1.0`）
#[inline]
pub(super) fn js_sign(x: f64) -> f64 {
    if x > 0.0 {
        1.0
    } else if x < 0.0 {
        -1.0
    } else {
        0.0
    }
}

pub(super) fn mean_arr(a: &[f64]) -> f64 {
    if a.is_empty() {
        return 0.0;
    }
    let mut s = 0.0;
    for &v in a {
        s += v;
    }
    s / a.len() as f64
}

pub(super) fn std_arr(a: &[f64]) -> f64 {
    if a.is_empty() {
        return 0.0;
    }
    let m = mean_arr(a);
    let mut s = 0.0;
    for &v in a {
        let d = v - m;
        s += d * d;
    }
    (s / a.len() as f64).sqrt()
}

pub(super) fn dot_arr(a: &[f64], b: &[f64]) -> f64 {
    let mut s = 0.0;
    for i in 0..a.len() {
        s += a[i] * b[i];
    }
    s
}

pub(super) fn norm_arr(a: &[f64]) -> f64 {
    dot_arr(a, a).sqrt()
}

pub(super) fn corrcoef_1d(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len();
    if n < 2 {
        return 0.0;
    }
    let ma = mean_arr(a);
    let mb = mean_arr(b);
    let (mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0);
    for i in 0..n {
        let da = a[i] - ma;
        let db = b[i] - mb;
        sab += da * db;
        saa += da * da;
        sbb += db * db;
    }
    let den = (saa * sbb).sqrt();
    if den > 1e-12 { sab / den } else { 0.0 }
}

pub(super) fn quantile_linear(vals: &[f64], qs: &[f64]) -> Vec<f64> {
    let mut sorted = vals.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let mut out = Vec::with_capacity(qs.len());
    for &q in qs {
        let idx = q * (n - 1) as f64;
        let lo = idx.floor() as usize;
        let hi = (lo + 1).min(n - 1);
        out.push(sorted[lo] + (idx - lo as f64) * (sorted[hi] - sorted[lo]));
    }
    out
}

pub(super) fn split_chunks<T>(arr: &[T], k: usize) -> Vec<&[T]> {
    let n = arr.len();
    let base = n / k;
    let rem = n % k;
    let mut out = Vec::with_capacity(k);
    let mut pos = 0;
    for i in 0..k {
        let sz = base + usize::from(i < rem);
        out.push(&arr[pos..pos + sz]);
        pos += sz;
    }
    out
}

pub(super) fn logsumexp_1d(v: &[f64]) -> f64 {
    let mut m = f64::NEG_INFINITY;
    for &x in v {
        if x > m {
            m = x;
        }
    }
    if !m.is_finite() {
        return m;
    }
    let mut s = 0.0;
    for &x in v {
        s += (x - m).exp();
    }
    m + s.ln()
}

pub(super) fn logaddexp(a: f64, b: f64) -> f64 {
    if a == f64::NEG_INFINITY {
        return b;
    }
    if b == f64::NEG_INFINITY {
        return a;
    }
    let mx = a.max(b);
    mx + ((a - mx).exp() + (b - mx).exp()).ln()
}

pub(super) fn logaddexp0(val: f64) -> f64 {
    if val > 0.0 {
        val + (-val).exp().ln_1p()
    } else {
        val.exp().ln_1p()
    }
}

pub(super) fn median_sorted_copy(arr: &[f64]) -> f64 {
    let mut s = arr.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    let mid = n >> 1;
    if (n & 1) == 1 {
        s[mid]
    } else {
        0.5 * (s[mid - 1] + s[mid])
    }
}
