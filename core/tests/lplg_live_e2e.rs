//! Live Rust `penelope_core::triangle` <-> `laertes_local_serve.py` `LPLG` v1 binary HTTP E2E test.
//!
//! Run against a live `laertes_local_serve.py` instance with:
//! `LAERTES_LIVE_PLUG_URL=http://127.0.0.1:<port> LAERTES_LOCAL_TOKEN=<tok> cargo test --locked -p penelope-core --test lplg_live_e2e -- --ignored --nocapture`

use penelope_core::triangle::backend::{
    local_spec_cfg, perform_latent_plug_handoff, ChatMessage, CompletionRequest, HttpOpenAiBackend,
    LtpInferenceBackend,
};
use penelope_core::triangle::protocol::{
    decode_latent_plug, encode_latent_plug, DualModeHandoff, LatentPlugPayload, LPLG_FLAG_SUBQ4,
};
use penelope_core::triangle::roles::TriangleRole;
use serde_json::{json, Value};
use std::io::Read;

fn build_subq4_data(k_tokens: u16, dim: u16, group_size: u16) -> Vec<u8> {
    let n_groups = (dim / group_size) as usize;
    let k = k_tokens as usize;
    let mut out = Vec::new();
    // >HH: group_size, reserved=0
    out.extend_from_slice(&group_size.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    // scales (fp16 little-endian 1.0 = 0x3C00)
    for _ in 0..(k * n_groups) {
        out.extend_from_slice(&0x3C00u16.to_le_bytes());
    }
    // mins (fp16 little-endian 0.25 = 0x3400)
    for _ in 0..(k * n_groups) {
        out.extend_from_slice(&0x3400u16.to_le_bytes());
    }
    // packed 4-bit nibbles (0x53 -> low=3, high=5)
    out.resize(out.len() + k * (dim as usize / 2), 0x53u8);
    out
}

#[test]
#[ignore = "requires live LAERTES_LIVE_PLUG_URL server"]
fn live_rust_to_python_lplg_binary_roundtrip_and_chat_hook() {
    let base_url = std::env::var("LAERTES_LIVE_PLUG_URL")
        .expect("LAERTES_LIVE_PLUG_URL must be set")
        .trim_end_matches('/')
        .to_string();
    let token = std::env::var("LAERTES_LOCAL_TOKEN")
        .expect("LAERTES_LOCAL_TOKEN must be set");
    let port: u16 = base_url
        .rsplit(':')
        .next()
        .and_then(|s| s.parse().ok())
        .expect("port in LAERTES_LIVE_PLUG_URL");

    let backend = HttpOpenAiBackend {
        utis_model: local_spec_cfg(port, TriangleRole::Utis),
        orchestrator_model: local_spec_cfg(port, TriangleRole::Orchestrator),
        telemach_model: local_spec_cfg(port, TriangleRole::Telemach),
        nostos_model: local_spec_cfg(port, TriangleRole::Nostos),
        cloud_worker_model: local_spec_cfg(port, TriangleRole::CloudWorker),
    };

    assert!(backend.role_is_local(TriangleRole::Nostos));
    assert!(backend.role_is_local(TriangleRole::Telemach));

    let raw_data = build_subq4_data(4, 32, 32);
    let payload = LatentPlugPayload::new(LPLG_FLAG_SUBQ4, 4, 32, raw_data);
    let expected_frame = encode_latent_plug(&payload, false).expect("encode_latent_plug");
    assert_eq!(&expected_frame[0..4], b"LPLG");

    // 1. Live POST /v1/triangle/plug via penelope_core::triangle::backend::perform_latent_plug_handoff
    let handoff = perform_latent_plug_handoff(
        &backend,
        TriangleRole::Nostos,
        TriangleRole::Telemach,
        &payload,
        false,
    );
    assert_eq!(
        handoff.mode,
        DualModeHandoff::WhiteBoxLatentPlug,
        "expected WhiteBoxLatentPlug handoff, fallback={:?}",
        handoff.fallback_reason
    );
    let plug_id = handoff
        .plug_id
        .expect("expected non-empty plug_id from live server");

    // 2. Unauthorized GET /v1/triangle/plug/<plug_id> must return 401
    let agent = ureq::AgentBuilder::new().build();
    let unauth = agent
        .get(&format!("{base_url}/v1/triangle/plug/{plug_id}"))
        .call();
    assert!(
        matches!(unauth, Err(ureq::Error::Status(401, _))),
        "expected 401 without token, got: {unauth:?}"
    );

    // 3. Raw binary GET /v1/triangle/plug/<plug_id> round-trips canonical LPLG frame byte-for-byte
    let raw_resp = agent
        .get(&format!("{base_url}/v1/triangle/plug/{plug_id}"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", "application/octet-stream")
        .call()
        .expect("raw GET /v1/triangle/plug/<id>");
    assert_eq!(raw_resp.status(), 200);
    let mut fetched = Vec::new();
    raw_resp
        .into_reader()
        .take(1024 * 1024)
        .read_to_end(&mut fetched)
        .unwrap();
    assert_eq!(fetched, expected_frame);
    let decoded = decode_latent_plug(&fetched).expect("decode_latent_plug");
    assert_eq!(decoded, payload);

    // 4. JSON metadata GET /v1/triangle/plug/<plug_id> confirms Python NumPy unpack succeeded
    let meta_resp = agent
        .get(&format!("{base_url}/v1/triangle/plug/{plug_id}"))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .expect("json GET /v1/triangle/plug/<id>");
    let meta_json: Value = meta_resp.into_json().expect("valid JSON");
    assert_eq!(meta_json["ok"], true);
    assert_eq!(meta_json["plug_id"], plug_id);
    assert_eq!(meta_json["mode"], "subq4");
    assert_eq!(meta_json["k_tokens"], 4);
    assert_eq!(meta_json["dim"], 32);
    assert_eq!(meta_json["tensor_shape"], json!([4, 32]));
    assert!(meta_json["tensor_norm"].as_f64().unwrap_or(0.0) > 0.0);

    // 5. POST /v1/chat/completions using X-Laertes-Latent-Plug triggers pre-warm hook cleanly
    let chat_resp = agent
        .post(&format!("{base_url}/v1/chat/completions"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("X-Laertes-Latent-Plug", &plug_id)
        .send_json(json!({
            "model": "nostos-local",
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .expect("POST /v1/chat/completions");
    assert_eq!(chat_resp.status(), 200);
    let chat_json: Value = chat_resp.into_json().expect("chat JSON");
    assert_eq!(chat_json["laertes_plug"]["plug_id"], plug_id);
    assert_eq!(chat_json["laertes_plug"]["prewarmed"], true);

    // 6. Full HttpOpenAiBackend::complete propagation with latent_plug_id
    let comp = backend
        .complete(&CompletionRequest {
            role: TriangleRole::Telemach,
            system: "sys".to_string(),
            messages: vec![ChatMessage::user("ping")],
            max_tokens: 32,
            temperature: 0.0,
            stop: vec![],
            assistant_prefill: None,
            latent_plug_id: Some(plug_id.clone()),
        })
        .expect("HttpOpenAiBackend::complete");
    assert!(comp.is_local);
    assert!(comp.text.contains(&plug_id), "unexpected completion text: {}", comp.text);
}
