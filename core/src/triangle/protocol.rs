//! LTP v1 binary wire framing & canonical `KnowledgePacket` model.

use crate::brief::{sha256, sha256_hex};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};

pub const TWP_MAGIC: [u8; 4] = *b"TWP1";
pub const LTP_MAGIC: [u8; 4] = *b"LTP1";
pub const LPLG_MAGIC: [u8; 4] = *b"LPLG";
pub const LTP_VERSION: u8 = 1;
pub const LTP_V2_PROTOCOL: &str = "LTP v2";
pub const HEADER_LEN: usize = 4 + 1 + 1 + 1 + 4 + 32; // 43 bytes
pub const LPLG_SUB_VERSION: u8 = 1;
pub const LPLG_INNER_HEADER_LEN: usize = 6; // >BBHH: sub_ver(u8), quant_flags(u8), k_tokens(u16), dim(u16)
pub const LPLG_FLAG_SUBQ4: u8 = 0x01;
pub const LPLG_FLAG_FP16: u8 = 0x02;
pub const FLAG_COMPRESSED: u8 = 0x01;
pub const FLAG_URGENT: u8 = 0x02;
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const COMPRESS_THRESHOLD: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MsgKind {
    TaskDispatch = 1,
    ToolBatch = 2,
    DiffProposal = 3,
    VerifyResult = 4,
    Escalation = 5,
    ContextDelta = 6,
    Heartbeat = 7,
    Ack = 8,
    LatentPlug = 9,
}

impl MsgKind {
    pub fn from_u8(v: u8) -> Result<Self, String> {
        match v {
            1 => Ok(Self::TaskDispatch),
            2 => Ok(Self::ToolBatch),
            3 => Ok(Self::DiffProposal),
            4 => Ok(Self::VerifyResult),
            5 => Ok(Self::Escalation),
            6 => Ok(Self::ContextDelta),
            7 => Ok(Self::Heartbeat),
            8 => Ok(Self::Ack),
            9 => Ok(Self::LatentPlug),
            _ => Err(format!("unknown LTP MsgKind: {v}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DualModeHandoff {
    WhiteBoxLatentPlug,
    HybridLtpV2PreWarm,
}

/// Selects the handoff transport mode between two Triangle roles:
/// local-to-local uses white-box latent plug (`LPLG`), while any cloud hop uses hybrid LTP v2 pre-warm.
pub fn select_handoff_mode(from_local: bool, to_local: bool) -> DualModeHandoff {
    if from_local && to_local {
        DualModeHandoff::WhiteBoxLatentPlug
    } else {
        DualModeHandoff::HybridLtpV2PreWarm
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRef {
    pub hash: String,
    pub kind: String,
    pub label: String,
    pub byte_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetGuard {
    pub max_cloud_tokens: u64,
    pub max_local_retries: u8,
}

impl Default for BudgetGuard {
    fn default() -> Self {
        Self {
            max_cloud_tokens: 24_000,
            max_local_retries: 2,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameTelemetry {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub escalated: bool,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgePacket {
    pub task_id: String,
    pub hop_index: u16,
    pub max_hops: u16,
    pub from_role: String,
    pub to_role: String,
    pub content_hash: String,
    pub parent_hash: Option<String>,
    pub context_refs: Vec<ContextRef>,
    pub utis_redaction_id: Option<String>,
    pub budget_guard: BudgetGuard,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<FrameTelemetry>,
    pub payload: Value,
}

impl KnowledgePacket {
    pub fn new(
        task_id: impl Into<String>,
        hop_index: u16,
        max_hops: u16,
        from_role: impl Into<String>,
        to_role: impl Into<String>,
        parent_hash: Option<String>,
        payload: Value,
    ) -> Self {
        let canonical = serde_json::to_vec(&payload).unwrap_or_default();
        let content_hash = sha256_hex(&canonical);
        Self {
            task_id: task_id.into(),
            hop_index,
            max_hops,
            from_role: from_role.into(),
            to_role: to_role.into(),
            content_hash,
            parent_hash,
            context_refs: Vec::new(),
            utis_redaction_id: None,
            budget_guard: BudgetGuard::default(),
            telemetry: None,
            payload,
        }
    }

    pub fn with_telemetry(mut self, telemetry: FrameTelemetry) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.task_id.trim().is_empty() {
            return Err("packet task_id cannot be empty".into());
        }
        if self.hop_index > self.max_hops {
            return Err(format!("hop limit exceeded: {} > {}", self.hop_index, self.max_hops));
        }
        if !is_sha256_hex(&self.content_hash) {
            return Err(format!("invalid content_hash: {}", self.content_hash));
        }
        // The hash must belong to this payload: an edited payload with a re-framed frame digest would
        // otherwise pass replay and the Merkle lineage check.
        let canonical = serde_json::to_vec(&self.payload).map_err(|e| format!("payload json: {e}"))?;
        if sha256_hex(&canonical) != self.content_hash {
            return Err(format!("content_hash does not match payload: {}", self.content_hash));
        }
        if let Some(ref p) = self.parent_hash {
            if !is_sha256_hex(p) {
                return Err(format!("invalid parent_hash: {p}"));
            }
        }
        for c in &self.context_refs {
            if !is_sha256_hex(&c.hash) {
                return Err(format!("invalid context_ref hash: {}", c.hash));
            }
        }
        Ok(())
    }
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub version: u8,
    pub flags: u8,
    pub kind: MsgKind,
    pub digest: [u8; 32],
    pub payload: Vec<u8>,
}

/// Encodes raw bytes into an LTP v1 binary frame with SHA-256 integrity and optional DEFLATE compression.
pub fn encode_bytes(kind: MsgKind, raw_payload: &[u8], urgent: bool) -> Result<Vec<u8>, String> {
    encode_bytes_with_magic(TWP_MAGIC, kind, raw_payload, urgent)
}

pub fn encode_bytes_with_magic(
    magic: [u8; 4],
    kind: MsgKind,
    raw_payload: &[u8],
    urgent: bool,
) -> Result<Vec<u8>, String> {
    if raw_payload.len() > MAX_DECOMPRESSED_BYTES {
        return Err(format!(
            "uncompressed payload exceeds MAX_DECOMPRESSED_BYTES ({} > {})",
            raw_payload.len(),
            MAX_DECOMPRESSED_BYTES
        ));
    }
    let digest = sha256(raw_payload);
    let mut flags = if urgent { FLAG_URGENT } else { 0 };
    let compressed_buf;
    let wire_slice: &[u8] = if raw_payload.len() >= COMPRESS_THRESHOLD {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw_payload)
            .map_err(|e| format!("ltp deflate write: {e}"))?;
        compressed_buf = enc.finish().map_err(|e| format!("ltp deflate finish: {e}"))?;
        if compressed_buf.len() < raw_payload.len() {
            flags |= FLAG_COMPRESSED;
            &compressed_buf
        } else {
            raw_payload
        }
    } else {
        raw_payload
    };

    if wire_slice.len() > MAX_FRAME_BYTES {
        return Err(format!(
            "encoded payload exceeds MAX_FRAME_BYTES ({} > {})",
            wire_slice.len(),
            MAX_FRAME_BYTES
        ));
    }

    let mut out = Vec::with_capacity(HEADER_LEN + wire_slice.len());
    out.extend_from_slice(&magic);
    out.push(LTP_VERSION);
    out.push(flags);
    out.push(kind as u8);
    out.extend_from_slice(&(wire_slice.len() as u32).to_be_bytes());
    out.extend_from_slice(&digest);
    out.extend_from_slice(wire_slice);
    Ok(out)
}

/// Typed `LPLG` v1 inner payload matching `panto/latent_plug.py` (`>BBHH` + raw quantized/fp16 bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatentPlugPayload {
    pub sub_ver: u8,
    pub quant_flags: u8,
    pub k_tokens: u16,
    pub dim: u16,
    pub data: Vec<u8>,
}

impl LatentPlugPayload {
    pub fn new(quant_flags: u8, k_tokens: u16, dim: u16, data: Vec<u8>) -> Self {
        Self {
            sub_ver: LPLG_SUB_VERSION,
            quant_flags,
            k_tokens,
            dim,
            data,
        }
    }
}

/// Encodes a `LatentPlugPayload` into a canonical 43-byte `LPLG` v1 outer frame + 6-byte `>BBHH` inner header.
pub fn encode_latent_plug(payload: &LatentPlugPayload, urgent: bool) -> Result<Vec<u8>, String> {
    if payload.sub_ver != LPLG_SUB_VERSION {
        return Err(format!("unsupported LPLG sub_ver: {}", payload.sub_ver));
    }
    if payload.quant_flags == 0 || (payload.quant_flags & !(LPLG_FLAG_SUBQ4 | LPLG_FLAG_FP16)) != 0 {
        return Err(format!("invalid LPLG quant_flags: {:#x}", payload.quant_flags));
    }
    let mut inner = Vec::with_capacity(LPLG_INNER_HEADER_LEN + payload.data.len());
    inner.push(payload.sub_ver);
    inner.push(payload.quant_flags);
    inner.extend_from_slice(&payload.k_tokens.to_be_bytes());
    inner.extend_from_slice(&payload.dim.to_be_bytes());
    inner.extend_from_slice(&payload.data);
    encode_bytes_with_magic(LPLG_MAGIC, MsgKind::LatentPlug, &inner, urgent)
}

/// Decodes and SHA-256-verifies a canonical `LPLG` v1 frame into a typed `LatentPlugPayload`.
pub fn decode_latent_plug(frame: &[u8]) -> Result<LatentPlugPayload, String> {
    if frame.len() < HEADER_LEN {
        return Err(format!("truncated LPLG header: {} bytes", frame.len()));
    }
    if frame[0..4] != LPLG_MAGIC {
        return Err("invalid LPLG magic bytes".into());
    }
    let dec = decode_bytes(frame)?;
    if dec.kind != MsgKind::LatentPlug {
        return Err(format!("unexpected LPLG MsgKind: {:?}", dec.kind));
    }
    if dec.payload.len() < LPLG_INNER_HEADER_LEN {
        return Err(format!("truncated LPLG inner header: {} bytes", dec.payload.len()));
    }
    let sub_ver = dec.payload[0];
    if sub_ver != LPLG_SUB_VERSION {
        return Err(format!("unsupported LPLG sub_ver: {sub_ver}"));
    }
    let quant_flags = dec.payload[1];
    if quant_flags == 0 || (quant_flags & !(LPLG_FLAG_SUBQ4 | LPLG_FLAG_FP16)) != 0 {
        return Err(format!("invalid LPLG quant_flags: {quant_flags:#x}"));
    }
    let k_tokens = u16::from_be_bytes([dec.payload[2], dec.payload[3]]);
    let dim = u16::from_be_bytes([dec.payload[4], dec.payload[5]]);
    let data = dec.payload[LPLG_INNER_HEADER_LEN..].to_vec();
    Ok(LatentPlugPayload {
        sub_ver,
        quant_flags,
        k_tokens,
        dim,
        data,
    })
}

/// Decodes and verifies a single LTP v1 binary frame, enforcing allocation & zip-bomb caps.
pub fn decode_bytes(frame: &[u8]) -> Result<DecodedFrame, String> {
    if frame.len() < HEADER_LEN {
        return Err(format!("truncated LTP header: {} bytes", frame.len()));
    }
    if frame[0..4] != TWP_MAGIC && frame[0..4] != LTP_MAGIC && frame[0..4] != LPLG_MAGIC {
        return Err("invalid TWP/LTP magic bytes".into());
    }
    let version = frame[4];
    if version != LTP_VERSION {
        return Err(format!("unsupported LTP version: {version}"));
    }
    let flags = frame[5];
    if flags & !(FLAG_COMPRESSED | FLAG_URGENT) != 0 {
        return Err(format!("unknown LTP flags: {flags:#x}"));
    }
    let kind = MsgKind::from_u8(frame[6])?;
    let payload_len = u32::from_be_bytes([frame[7], frame[8], frame[9], frame[10]]) as usize;
    if payload_len > MAX_FRAME_BYTES {
        return Err(format!(
            "LTP frame payload_len {payload_len} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})"
        ));
    }
    if frame.len() != HEADER_LEN + payload_len {
        return Err(format!(
            "LTP frame length mismatch: got {} payload bytes, expected {}",
            frame.len() - HEADER_LEN,
            payload_len
        ));
    }
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&frame[11..43]);
    let wire_slice = &frame[HEADER_LEN..HEADER_LEN + payload_len];

    let payload = if flags & FLAG_COMPRESSED != 0 {
        let decoder = DeflateDecoder::new(wire_slice);
        let mut limited = decoder.take((MAX_DECOMPRESSED_BYTES as u64) + 1);
        let mut decompressed = Vec::new();
        limited
            .read_to_end(&mut decompressed)
            .map_err(|e| format!("ltp deflate decode: {e}"))?;
        if decompressed.len() > MAX_DECOMPRESSED_BYTES {
            return Err(format!(
                "decompressed payload exceeds MAX_DECOMPRESSED_BYTES ({MAX_DECOMPRESSED_BYTES})"
            ));
        }
        decompressed
    } else {
        wire_slice.to_vec()
    };

    if sha256(&payload) != digest {
        return Err("LTP SHA-256 integrity mismatch".into());
    }
    Ok(DecodedFrame {
        version,
        flags,
        kind,
        digest,
        payload,
    })
}

pub fn encode_packet(kind: MsgKind, packet: &KnowledgePacket, urgent: bool) -> Result<Vec<u8>, String> {
    packet.validate()?;
    let bytes = serde_json::to_vec(packet).map_err(|e| format!("serialize packet: {e}"))?;
    encode_bytes(kind, &bytes, urgent)
}

pub fn decode_packet(frame: &[u8]) -> Result<(MsgKind, KnowledgePacket), String> {
    let dec = decode_bytes(frame)?;
    let packet: KnowledgePacket =
        serde_json::from_slice(&dec.payload).map_err(|e| format!("deserialize packet: {e}"))?;
    packet.validate()?;
    Ok((dec.kind, packet))
}

/// Bounded gzip decompression (bomb-safe helper shared by CLI release updater).
pub fn gunzip_limited(bytes: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    let gz = flate2::read::GzDecoder::new(bytes);
    let mut out = Vec::new();
    gz.take((max_out + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| format!("gzip decompress: {e}"))?;
    if out.len() > max_out {
        return Err(format!("decompressed gzip archive exceeds {max_out} byte limit"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_uncompressed_and_compressed_packets() {
        let small = KnowledgePacket::new(
            "task-1",
            0,
            6,
            "utis",
            "orchestrator",
            None,
            json!({"ask": "fix parser"}),
        );
        let raw_frame = encode_packet(MsgKind::TaskDispatch, &small, false).unwrap();
        assert_eq!(raw_frame[5] & FLAG_COMPRESSED, 0, "small payload stays uncompressed");
        let (kind, decoded) = decode_packet(&raw_frame).unwrap();
        assert_eq!(kind, MsgKind::TaskDispatch);
        assert_eq!(decoded, small);

        // Large repetitive payload triggers compression automatically
        let big_text = "repetitive context block for ltp compression ".repeat(40);
        let big = KnowledgePacket::new(
            "task-2",
            1,
            6,
            "orchestrator",
            "telemach",
            Some(small.content_hash.clone()),
            json!({"blob": big_text}),
        );
        let comp_frame = encode_packet(MsgKind::DiffProposal, &big, true).unwrap();
        assert_ne!(comp_frame[5] & FLAG_COMPRESSED, 0, "compressible >= 512B compresses");
        assert_ne!(comp_frame[5] & FLAG_URGENT, 0);
        let (k2, d2) = decode_packet(&comp_frame).unwrap();
        assert_eq!(k2, MsgKind::DiffProposal);
        assert_eq!(d2, big);
    }

    #[test]
    fn rejects_corrupted_digest_bad_magic_oversized_frame_and_zip_bomb() {
        let pkt = KnowledgePacket::new("t-err", 0, 6, "utis", "nostos", None, json!({"ok": true}));
        let mut frame = encode_packet(MsgKind::Ack, &pkt, false).unwrap();

        // Flip payload bit -> SHA-256 mismatch
        let last = frame.len() - 1;
        frame[last] ^= 0x55;
        assert!(decode_packet(&frame).is_err());

        // Oversized header declared before reading
        let mut oversized = vec![0u8; HEADER_LEN];
        oversized[0..4].copy_from_slice(&LTP_MAGIC);
        oversized[4] = LTP_VERSION;
        oversized[6] = MsgKind::Ack as u8;
        let too_big = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
        oversized[7..11].copy_from_slice(&too_big);
        let err = decode_bytes(&oversized).unwrap_err();
        assert!(err.contains("MAX_FRAME_BYTES"), "{err}");

        // Bad magic
        let mut bad_magic = oversized.clone();
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(decode_bytes(&bad_magic).is_err());

        // Hop limit violation rejected at packet validation
        let bad_hop = KnowledgePacket::new("t-hop", 7, 6, "telemach", "nostos", None, json!({}));
        assert!(encode_packet(MsgKind::Escalation, &bad_hop, false).is_err());

        // Decompression bomb craft: compress (MAX_DECOMPRESSED_BYTES + 1024) zero bytes
        let bomb_raw = vec![0u8; MAX_DECOMPRESSED_BYTES + 1024];
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&bomb_raw).unwrap();
        let bomb_comp = enc.finish().unwrap();
        assert!(bomb_comp.len() < MAX_FRAME_BYTES);
        let mut bomb_frame = Vec::with_capacity(HEADER_LEN + bomb_comp.len());
        bomb_frame.extend_from_slice(&LTP_MAGIC);
        bomb_frame.push(LTP_VERSION);
        bomb_frame.push(FLAG_COMPRESSED);
        bomb_frame.push(MsgKind::ContextDelta as u8);
        bomb_frame.extend_from_slice(&(bomb_comp.len() as u32).to_be_bytes());
        bomb_frame.extend_from_slice(&sha256(&bomb_raw));
        bomb_frame.extend_from_slice(&bomb_comp);
        let bomb_err = decode_bytes(&bomb_frame).unwrap_err();
        assert!(bomb_err.contains("MAX_DECOMPRESSED_BYTES"), "{bomb_err}");
    }

    #[test]
    fn raw_frame_codec_throughput_benchmark_sanity() {
        let payload = br#"{"task":"t-bench","op":"run_tests","files":["src/lib.rs"]}"#;
        let frames = 2_000usize;
        let start = std::time::Instant::now();
        for _ in 0..frames {
            let f = encode_bytes(MsgKind::ToolBatch, payload, false).unwrap();
            let dec = decode_bytes(&f).unwrap();
            assert_eq!(dec.payload, payload);
        }
        let secs = start.elapsed().as_secs_f64().max(1e-6);
        let fps = (frames as f64) / secs;
        assert!(fps > 5_000.0, "expected fast codec even in unoptimized debug build, got {fps:.0} fps");
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        let pkt = KnowledgePacket::new(
            "t-trail",
            0,
            2,
            "utis",
            "orchestrator",
            None,
            serde_json::json!({"ok": true}),
        );
        let mut frame = encode_packet(MsgKind::TaskDispatch, &pkt, false).expect("encode");
        frame.extend_from_slice(&[0xDE, 0xAD]);
        let err = decode_bytes(&frame).unwrap_err();
        assert!(err.contains("length mismatch"), "unexpected err: {err}");
    }

    #[test]
    fn twp_magic_and_legacy_ltp_magic_both_decode() {
        let payload = br#"{"protocol":"TWP1"}"#;
        let mut frame = encode_bytes(MsgKind::TaskDispatch, payload, false).unwrap();
        assert_eq!(&frame[0..4], &TWP_MAGIC);
        assert_eq!(decode_bytes(&frame).unwrap().payload, payload);
        frame[0..4].copy_from_slice(&LTP_MAGIC);
        assert_eq!(decode_bytes(&frame).unwrap().payload, payload);
    }

    #[test]
    fn v2_frame_telemetry_persists_in_journal_with_valid_merkle_lineage() {
        let dir = std::env::temp_dir().join(format!(
            "penelope-ltp-v2-tele-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = crate::triangle::store::ArtifactStore::open(&dir).unwrap();
        let journal = store.journal();
        let p0 = KnowledgePacket::new("t-v2", 0, 8, "utis", "orchestrator", None, json!({"ok": true}))
            .with_telemetry(FrameTelemetry {
                role: "utis".into(),
                slot_id: None,
                in_tokens: 120,
                out_tokens: 45,
                escalated: false,
                latency_ms: 4,
                contract_hash: None,
            });
        let p1 = KnowledgePacket::new(
            "t-v2",
            1,
            8,
            "telemach",
            "nostos",
            Some(p0.content_hash.clone()),
            json!({"slot": "models.py::User.validate"}),
        )
        .with_telemetry(FrameTelemetry {
            role: "telemach".into(),
            slot_id: Some("models.py::User.validate".into()),
            in_tokens: 340,
            out_tokens: 112,
            escalated: false,
            latency_ms: 195,
            contract_hash: Some("a".repeat(64)),
        });
        journal.append(MsgKind::TaskDispatch, &p0, false).unwrap();
        journal.append(MsgKind::DiffProposal, &p1, false).unwrap();
        let entries = journal.replay_and_recover().unwrap();
        crate::triangle::store::LtpJournal::verify_lineage(&entries).unwrap();
        assert_eq!(entries.len(), 2);
        let t1 = entries[1].1.telemetry.as_ref().expect("telemetry preserved");
        assert_eq!(t1.role, "telemach");
        assert_eq!(t1.slot_id.as_deref(), Some("models.py::User.validate"));
        assert_eq!(t1.in_tokens, 340);
        assert_eq!(t1.out_tokens, 112);
        assert!(!t1.escalated);
        assert_eq!(t1.latency_ms, 195);
        assert_eq!(t1.contract_hash.as_deref(), Some("a".repeat(64).as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latent_plug_msg_kind_wire_roundtrip_and_dual_mode_handoff() {
        assert_eq!(MsgKind::LatentPlug as u8, 9);
        assert_eq!(MsgKind::from_u8(9), Ok(MsgKind::LatentPlug));
        assert!(MsgKind::from_u8(10).is_err());
        assert_eq!(LPLG_MAGIC, *b"LPLG");

        assert_eq!(select_handoff_mode(true, true), DualModeHandoff::WhiteBoxLatentPlug);
        assert_eq!(select_handoff_mode(true, false), DualModeHandoff::HybridLtpV2PreWarm);
        assert_eq!(select_handoff_mode(false, true), DualModeHandoff::HybridLtpV2PreWarm);
        assert_eq!(select_handoff_mode(false, false), DualModeHandoff::HybridLtpV2PreWarm);

        let raw_kv = b"latent-kv-plug-payload";
        let frame = encode_bytes(MsgKind::LatentPlug, raw_kv, true).unwrap();
        let dec = decode_bytes(&frame).unwrap();
        assert_eq!(dec.kind, MsgKind::LatentPlug);
        assert_eq!(dec.payload, raw_kv);
        assert_ne!(dec.flags & FLAG_URGENT, 0);

        // Also accept explicit LPLG_MAGIC header framing.
        let mut lplg_frame = frame.clone();
        lplg_frame[0..4].copy_from_slice(&LPLG_MAGIC);
        let lplg_dec = decode_bytes(&lplg_frame).unwrap();
        assert_eq!(lplg_dec.kind, MsgKind::LatentPlug);
        assert_eq!(lplg_dec.payload, raw_kv);

        let pkt = KnowledgePacket::new(
            "t-lplg",
            1,
            6,
            "telemach",
            "nostos",
            None,
            json!({ "kv_layers": 28, "mode": "white_box" }),
        );
        let pkt_frame = encode_packet(MsgKind::LatentPlug, &pkt, false).unwrap();
        let (kind, dec_pkt) = decode_packet(&pkt_frame).unwrap();
        assert_eq!(kind, MsgKind::LatentPlug);
        assert_eq!(dec_pkt, pkt);
    }

    #[test]
    fn latent_plug_payload_encodes_43b_outer_and_6b_inner_header_and_verifies_sha256() {
        let payload = LatentPlugPayload::new(LPLG_FLAG_SUBQ4, 16, 128, vec![0x12, 0x34, 0x56, 0x78]);
        let frame = encode_latent_plug(&payload, true).unwrap();
        assert_eq!(&frame[0..4], b"LPLG");
        assert_eq!(frame[4], 1);
        assert_ne!(frame[5] & FLAG_URGENT, 0);
        assert_eq!(frame[6], MsgKind::LatentPlug as u8);
        assert_eq!(u32::from_be_bytes([frame[7], frame[8], frame[9], frame[10]]) as usize, 6 + 4);
        assert_eq!(frame.len(), HEADER_LEN + LPLG_INNER_HEADER_LEN + 4);
        // Check inner >BBHH header bytes
        assert_eq!(&frame[HEADER_LEN..HEADER_LEN + 6], &[1, LPLG_FLAG_SUBQ4, 0, 16, 0, 128]);
        let decoded = decode_latent_plug(&frame).unwrap();
        assert_eq!(decoded, payload);

        // Tampering payload triggers SHA-256 failure
        let mut tampered = frame.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(decode_latent_plug(&tampered).unwrap_err().contains("SHA-256"));

        // Large FP16 payload compresses cleanly and round-trips
        let fp16_data = vec![0x3Cu8; 1024];
        let fp16_plug = LatentPlugPayload::new(LPLG_FLAG_FP16, 8, 64, fp16_data);
        let fp16_frame = encode_latent_plug(&fp16_plug, false).unwrap();
        assert_ne!(fp16_frame[5] & FLAG_COMPRESSED, 0);
        assert_eq!(decode_latent_plug(&fp16_frame).unwrap(), fp16_plug);

        // Wrong magic rejected
        let mut bad_magic = fp16_frame.clone();
        bad_magic[0..4].copy_from_slice(&TWP_MAGIC);
        assert!(decode_latent_plug(&bad_magic).is_err());
    }
}
