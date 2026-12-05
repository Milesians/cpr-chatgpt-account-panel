use cpr_chatgpt_account_panel::probe::fingerprint::{
    Bank, DIMENSION, Output, generate_challenges, parse_numbers,
};
use cpr_chatgpt_account_panel::probe::modeltrace::{self, Completion};
use cpr_chatgpt_account_panel::probe::verdict::Level;
use serde_json::{Value, json};

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * 1_f64.max(a.abs()).max(b.abs())
}

#[test]
fn embedded_bank_loads() {
    let bank = Bank::embedded();
    assert_eq!(bank.models.len(), 22);
    assert!(bank.is_v6());
    assert!(bank.has_model("gpt-6.1-sol"));
    assert_eq!(bank.resolve_model("gpt-6.1-sol"), "gpt-6.1-sol");
    assert!(bank.active_aliases().is_empty());
}

#[test]
fn rejects_bad_banks() {
    for doc in [
        "{",
        r#"{"models":[]}"#,
        r#"{"models":[{"id":"a","counts":[1,2,3]}]}"#,
        r#"{"models":[{"id":"a","counts":[]}]}"#,
    ] {
        assert!(Bank::parse(doc.as_bytes()).is_err(), "{doc}");
    }
    let missing_engine = json!({
        "models": [{"id": "a", "counts": vec![1.0; DIMENSION]}],
        "calibration": {"1": {"beta": 1.0}, "2": {"beta": 1.0}, "3": {"beta": 1.0}},
    });
    assert!(
        Bank::parse(missing_engine.to_string().as_bytes())
            .unwrap_err()
            .contains("v6_portable")
    );

    let mut bad_v6: Value =
        serde_json::from_slice(cpr_chatgpt_account_panel::probe::fingerprint::EMBEDDED_BANK)
            .unwrap();
    bad_v6["v6_portable"]["hazard"] = Value::String("!!!not-base64!!!".into());
    assert!(
        Bank::parse(bad_v6.to_string().as_bytes())
            .unwrap_err()
            .contains("base64")
    );
}

#[test]
fn parse_numbers_matches_the_go_port() {
    let cases: &[(&str, &[usize])] = &[
        ("[1, 2, 355]", &[1, 2, 355]),
        ("5, 0, 356, 1000, 7", &[5, 7]),
        ("007 042 000", &[7, 42]),
        ("99999999999999999999, 3", &[3]),
        ("1 2 and 3 4 5", &[3, 4, 5]),
        ("1 2 then 3 4", &[1, 2]),
        ("1、2，3", &[1, 2, 3]),
        ("第1个是12，然后是34", &[1]),
        ("第1个是12，然后是34 56 78", &[34, 56, 78]),
        ("１２３ 4", &[4]),
        ("none", &[]),
        ("", &[]),
    ];
    for (text, want) in cases {
        assert_eq!(parse_numbers(text), *want, "{text}");
    }
}

/// 黄金向量由 ModelTrace 自己的 JS 实现生成（static/fingerprint-core.js + v6 unified_bank.json）
#[test]
fn golden_against_modeltrace_js() {
    let raw = std::fs::read("tests/data/golden.json").unwrap();
    let golden: Value = serde_json::from_slice(&raw).unwrap();
    let bank = Bank::embedded();
    let cases = golden["cases"].as_array().unwrap();
    assert!(cases.len() >= 60);
    let (mut real_total, mut real_correct) = (0, 0);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let texts: Vec<(String, usize)> = case["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| {
                (
                    o["text"].as_str().unwrap().to_owned(),
                    usize::try_from(o["expected_count"].as_u64().unwrap_or(0)).unwrap(),
                )
            })
            .collect();
        let outputs: Vec<Output<'_>> = texts
            .iter()
            .map(|(t, n)| Output {
                text: t,
                expected_count: *n,
            })
            .collect();
        let (_, got) = bank.analyze(&outputs);
        let want = &case["expected"];
        if want.get("error").is_some() {
            assert!(
                got.is_none(),
                "{name}: JS rejected the outputs but Rust accepted them"
            );
            continue;
        }
        let got = got.unwrap_or_else(|| panic!("{name}: JS accepted the outputs but Rust did not"));
        assert_eq!(
            got.prediction,
            want["prediction"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            got.family_prediction,
            want["family_prediction"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            got.used_outputs as u64,
            want["used_outputs"].as_u64().unwrap(),
            "{name}"
        );
        assert!(
            near(got.probability, want["probability"].as_f64().unwrap()),
            "{name}: prob {} vs {}",
            got.probability,
            want["probability"]
        );
        assert!(
            near(
                got.in_library_probability.unwrap(),
                want["in_library_probability"].as_f64().unwrap()
            ),
            "{name}: in_library_probability {} vs {}",
            got.in_library_probability.unwrap(),
            want["in_library_probability"]
        );
        assert!(
            near(
                got.unknown_probability.unwrap(),
                want["unknown_probability"].as_f64().unwrap()
            ),
            "{name}: unknown_probability {} vs {}",
            got.unknown_probability.unwrap(),
            want["unknown_probability"]
        );
        assert_eq!(
            got.decision.as_deref(),
            want["decision"].as_str(),
            "{name}: decision"
        );
        assert_eq!(
            got.accepted_model.as_deref(),
            want["accepted_model"].as_str(),
            "{name}: accepted_model"
        );
        assert_eq!(
            got.reject_reason.as_deref(),
            want["reject_reason"].as_str(),
            "{name}: reject_reason"
        );
        assert!(
            near(
                got.family_probability,
                want["family_probability"].as_f64().unwrap()
            ),
            "{name}: family_probability"
        );
        assert_eq!(
            got.calibration.queries,
            want["calibration"]["queries"].as_str().unwrap(),
            "{name}"
        );
        for (i, d) in want["diagnostics"].as_array().unwrap().iter().enumerate() {
            assert_eq!(
                got.diagnostics[i].parsed_numbers as u64,
                d["parsed_numbers"].as_u64().unwrap(),
                "{name}"
            );
            assert_eq!(
                got.diagnostics[i].accepted,
                d["accepted"].as_bool().unwrap(),
                "{name}"
            );
        }
        let results = want["results"].as_array().unwrap();
        assert_eq!(got.results.len(), results.len());
        for (g, w) in got.results.iter().zip(results) {
            assert_eq!(g.model, w["model"].as_str().unwrap(), "{name}");
            assert_eq!(g.family_name, w["family_name"].as_str().unwrap(), "{name}");
            for (field, value) in [
                ("probability", g.probability),
                ("in_library_probability", g.in_library_probability.unwrap()),
                ("profile_similarity", g.profile_similarity),
                ("score", g.score),
                ("conditional_probability", g.conditional_probability),
            ] {
                assert!(
                    near(value, w[field].as_f64().unwrap()),
                    "{name} {} {field}: {value} vs {}",
                    g.model,
                    w[field]
                );
            }
        }
        if let Some(model) = name.strip_prefix("real/") {
            real_total += 1;
            if model.starts_with(&format!("{}/", got.prediction)) {
                real_correct += 1;
            }
        }
    }
    assert!(real_total >= 44);
    assert!(
        real_correct * 10 >= real_total * 9,
        "{real_correct}/{real_total}"
    );
}

#[test]
fn legacy_robust_bank_remains_compatible() {
    let mut centroid_a = vec![0.0_f64; DIMENSION];
    centroid_a[0] = 1.0;
    let mut centroid_b = vec![0.0_f64; DIMENSION];
    centroid_b[DIMENSION - 1] = 1.0;

    let ob_dim = 4 * 16 + 10;
    let mut ob_a = vec![0.0_f64; ob_dim];
    ob_a[0] = 1.0;
    let mut ob_b = vec![0.0_f64; ob_dim];
    ob_b[15] = 1.0;

    let doc = json!({
        "models": [
            {
                "id": "gpt-6-astra",
                "display_name": "gpt-6-astra",
                "family": "gpt",
                "family_name": "GPT",
                "counts": vec![1.0; DIMENSION],
            },
            {
                "id": "claude-sonnet-4-6",
                "display_name": "claude-sonnet-4-6",
                "family": "claude",
                "family_name": "Claude",
                "counts": vec![2.0; DIMENSION],
            }
        ],
        "robust": {
            "hellinger": {
                "feature_mean": vec![0.0; DIMENSION],
                "feature_scale": vec![1.0; DIMENSION],
                "nuisance_basis": [],
                "centroids": [centroid_a, centroid_b],
            },
            "ordered_blocks": {
                "weight": 0.25,
                "feature_mean": vec![0.0; ob_dim],
                "feature_scale": vec![1.0; ob_dim],
                "nuisance_basis": [],
                "centroids": [ob_a, ob_b],
                "environment_centroids": [[ob_a, ob_b]],
            }
        },
        "calibration": {
            "1": {"beta": 1.5, "cv_accuracy": 0.9},
            "2": {"beta": 1.5, "cv_accuracy": 0.9},
            "3": {"beta": 1.5, "cv_accuracy": 0.9},
        }
    });

    let bank = Bank::parse(doc.to_string().as_bytes()).unwrap();
    assert!(!bank.is_v6());
    // 旧库不含 gpt-6.1-sol，别名自动回退到 gpt-6-astra
    assert_eq!(bank.resolve_model("gpt-6.1-sol"), "gpt-6-astra");
    assert_eq!(bank.active_aliases(), vec![("gpt-6.1-sol", "gpt-6-astra")]);

    let seq = vec!["1"; 120].join(" ");
    let cs = vec![cpr_chatgpt_account_panel::probe::fingerprint::Challenge {
        id: "p1".into(),
        expected_count: 120,
        prompt: String::new(),
    }];
    let comp = vec![Completion {
        text: seq,
        ..Completion::default()
    }];
    let res = modeltrace::analyze(&bank, "legacy", "gpt-6.1-sol", &cs, &comp);
    assert_eq!(res.fingerprint, "gpt-6-astra");
    assert!(res.in_bank);
    assert!(res.decision.is_none());
    assert!(res.unknown_probability.is_none());
    let v = modeltrace::verdict(&res);
    assert_ne!(v.level, Level::Unknown);
}

#[test]
fn challenges_have_distinct_lengths_and_are_deterministic() {
    let mut counter = 0_u8;
    let mut fixed = |buf: &mut [u8]| {
        for b in buf {
            *b = counter;
            counter = counter.wrapping_add(37);
        }
        Ok(())
    };
    let a = generate_challenges(&mut fixed, 3).unwrap();
    let mut counter = 0_u8;
    let mut fixed = |buf: &mut [u8]| {
        for b in buf {
            *b = counter;
            counter = counter.wrapping_add(37);
        }
        Ok(())
    };
    let b = generate_challenges(&mut fixed, 3).unwrap();
    assert_eq!(a, b);
    let mut lengths: Vec<usize> = a.iter().map(|c| c.expected_count).collect();
    lengths.sort_unstable();
    lengths.dedup();
    assert_eq!(lengths.len(), 3);

    let range_phrases = [
        "取值范围为 1 至 355（含端点）的整数",
        "闭区间 [1, 355] 内的整数",
        "范围在 1 到 355（含端点）的整数",
    ];
    let mut seen_ranges = Vec::new();
    for c in &a {
        assert!((308..=342).contains(&c.expected_count));
        let matched = range_phrases
            .iter()
            .find(|&&phrase| {
                c.prompt
                    .contains(&format!(" {} 个{phrase}", c.expected_count))
            })
            .unwrap_or_else(|| panic!("prompt missing expected v6 range phrase: {}", c.prompt));
        seen_ranges.push(*matched);
        assert!(c.prompt.contains("禁止调用或借助任何工具"));
        assert!(c.id.starts_with("probe-"));
    }
    seen_ranges.sort_unstable();
    seen_ranges.dedup();
    assert_eq!(seen_ranges.len(), 3);

    let mut empty = |_: &mut [u8]| Err("exhausted".to_owned());
    assert!(generate_challenges(&mut empty, 3).is_err());
    assert!(generate_challenges(&mut fixed, 0).is_err());
    assert!(generate_challenges(&mut fixed, 36).is_err());
}

#[test]
fn modeltrace_verdicts() {
    let bank = Bank::embedded();
    let challenges = modeltrace::challenges().unwrap();
    // 拒答：没有数字
    let refused: Vec<Completion> = challenges
        .iter()
        .map(|_| Completion {
            text: "抱歉".into(),
            ..Completion::default()
        })
        .collect();
    let r = modeltrace::analyze(&bank, "c", "gpt-6-astra", &challenges, &refused);
    assert_eq!(r.used_outputs, 0);
    assert_eq!(modeltrace::verdict(&r).level, Level::Unknown);

    // 合成伪随机序列：v6 开放集触发库外拒识
    let numbers: Vec<Completion> = challenges
        .iter()
        .enumerate()
        .map(|(i, c)| Completion {
            text: (0..c.expected_count)
                .map(|n| ((n * 37 + i * 11) % 355 + 1).to_string())
                .collect::<Vec<_>>()
                .join(","),
            ..Completion::default()
        })
        .collect();
    let r = modeltrace::analyze(&bank, "c", "not-in-bank", &challenges, &numbers);
    assert!(!r.in_bank);
    assert_eq!(modeltrace::verdict(&r).level, Level::Unknown);

    // v6 已直接收录 gpt-6.1-sol，不应再显示旧别名
    let r = modeltrace::analyze(&bank, "c", "gpt-6.1-sol", &challenges, &numbers);
    assert_eq!(r.fingerprint, "");
    assert!(r.in_bank);
    assert_eq!(r.decision.as_deref(), Some("reject"));
    assert_eq!(
        r.reject_reason.as_deref(),
        Some("outside_library_or_incompatible")
    );
    assert!(r.unknown_probability.unwrap() > 0.9);
    let v = modeltrace::verdict(&r);
    assert_eq!(v.level, Level::Unknown);
    assert!(v.reason.contains("指纹库拒绝归因"));
    let total: f64 = r.candidates.iter().map(|c| c.probability).sum();
    assert!(total + r.unknown_probability.unwrap() <= 1.0 + 1e-9);

    // 真实参考样本：测本身为 Ok，冒充其他模型为 Degraded
    let raw = std::fs::read("tests/data/golden.json").unwrap();
    let golden: Value = serde_json::from_slice(&raw).unwrap();
    let real_sol = golden["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "real/gpt-6.1-sol/3")
        .unwrap();
    let real_challenges: Vec<_> = real_sol["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(
            |(i, o)| cpr_chatgpt_account_panel::probe::fingerprint::Challenge {
                id: format!("real-{i}"),
                expected_count: usize::try_from(o["expected_count"].as_u64().unwrap()).unwrap(),
                prompt: String::new(),
            },
        )
        .collect();
    let real_completions: Vec<_> = real_sol["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| Completion {
            text: o["text"].as_str().unwrap().to_owned(),
            ..Completion::default()
        })
        .collect();

    let ok_res = modeltrace::analyze(
        &bank,
        "c",
        "gpt-6.1-sol",
        &real_challenges,
        &real_completions,
    );
    assert_eq!(ok_res.decision.as_deref(), Some("accept"));
    assert_eq!(modeltrace::verdict(&ok_res).level, Level::Ok);

    let deg_res = modeltrace::analyze(&bank, "c", "gpt-5.4", &real_challenges, &real_completions);
    assert_eq!(deg_res.prediction, "gpt-6.1-sol");
    assert_eq!(modeltrace::verdict(&deg_res).level, Level::Degraded);
}
