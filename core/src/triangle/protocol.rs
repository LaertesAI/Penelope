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
pub const LPLG_SUB_VERSION_V2: u8 = 2;
pub const LPLG_INNER_HEADER_LEN: usize = 6; // >BBHH: sub_ver(u8), quant_flags(u8), k_tokens(u16), dim(u16)
pub const LPLG_FLAG_SUBQ4: u8 = 0x01;
pub const LPLG_FLAG_FP16: u8 = 0x02;
pub const LPLG_FLAG_ROTATED_SUBQ4_E8M0: u8 = 0x04;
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

    pub fn new_v2(quant_flags: u8, k_tokens: u16, dim: u16, data: Vec<u8>) -> Self {
        Self {
            sub_ver: LPLG_SUB_VERSION_V2,
            quant_flags,
            k_tokens,
            dim,
            data,
        }
    }
}

fn validate_lplg_header(sub_ver: u8, quant_flags: u8) -> Result<(), String> {
    if sub_ver != LPLG_SUB_VERSION && sub_ver != LPLG_SUB_VERSION_V2 {
        return Err(format!("unsupported LPLG sub_ver: {sub_ver}"));
    }
    let allowed = LPLG_FLAG_SUBQ4 | LPLG_FLAG_FP16 | LPLG_FLAG_ROTATED_SUBQ4_E8M0;
    if quant_flags == 0 || (quant_flags & !allowed) != 0 {
        return Err(format!("invalid LPLG quant_flags: {quant_flags:#x}"));
    }
    if (quant_flags & LPLG_FLAG_ROTATED_SUBQ4_E8M0) != 0 && sub_ver < LPLG_SUB_VERSION_V2 {
        return Err(format!(
            "rotated_subq4_e8m0 requires sub_ver >= {LPLG_SUB_VERSION_V2}, got {sub_ver}"
        ));
    }
    Ok(())
}

/// Encodes a `LatentPlugPayload` into a canonical 43-byte `LPLG` v1 outer frame + 6-byte `>BBHH` inner header.
pub fn encode_latent_plug(payload: &LatentPlugPayload, urgent: bool) -> Result<Vec<u8>, String> {
    validate_lplg_header(payload.sub_ver, payload.quant_flags)?;
    let mut inner = Vec::with_capacity(LPLG_INNER_HEADER_LEN + payload.data.len());
    inner.push(payload.sub_ver);
    inner.push(payload.quant_flags);
    inner.extend_from_slice(&payload.k_tokens.to_be_bytes());
    inner.extend_from_slice(&payload.dim.to_be_bytes());
    inner.extend_from_slice(&payload.data);
    encode_bytes_with_magic(LPLG_MAGIC, MsgKind::LatentPlug, &inner, urgent)
}

/// Decodes and SHA-256-verifies a canonical `LPLG` v1/v2 frame into a typed `LatentPlugPayload`.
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
    let quant_flags = dec.payload[1];
    validate_lplg_header(sub_ver, quant_flags)?;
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

fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn fwht_signs(dim: usize, seed: u16) -> (Vec<f32>, Vec<f32>) {
    let mut st = (seed as u64) ^ 0xa5a5_5a5a_1234_5678;
    let mut mk = || {
        (0..dim)
            .map(|_| if (splitmix64_next(&mut st) & 1) == 0 { -1.0f32 } else { 1.0f32 })
            .collect()
    };
    (mk(), mk())
}

fn fwht_pow2_inplace(buf: &mut [f32]) {
    let d = buf.len();
    if d <= 1 {
        return;
    }
    let mut step = 1usize;
    while step < d {
        for chunk in buf.chunks_exact_mut(step * 2) {
            let (left, right) = chunk.split_at_mut(step);
            for i in 0..step {
                let a = left[i];
                let b = right[i];
                left[i] = a + b;
                right[i] = a - b;
            }
        }
        step <<= 1;
    }
    let scale = 1.0f32 / (d as f32).sqrt();
    for v in buf.iter_mut() {
        *v *= scale;
    }
}

fn fwht_block_inplace(buf: &mut [f32], block_size: usize) {
    if block_size <= 1 {
        return;
    }
    for block in buf.chunks_exact_mut(block_size) {
        fwht_pow2_inplace(block);
    }
}

fn fwht_rotate_row(row: &[f32], s1: &[f32], s2: &[f32]) -> Vec<f32> {
    let d = row.len();
    if d <= 1 {
        return row.to_vec();
    }
    let b = d & d.wrapping_neg();
    let mut y: Vec<f32> = row.iter().zip(s1.iter()).map(|(x, s)| x * s).collect();
    if b == d {
        fwht_pow2_inplace(&mut y);
        return y;
    }
    if b >= 2 {
        let k = d / b;
        fwht_block_inplace(&mut y, b);
        let mut trans = vec![0.0f32; d];
        for r in 0..k {
            for c in 0..b {
                trans[c * k + r] = y[r * b + c];
            }
        }
        for i in 0..d {
            trans[i] *= s2[i];
        }
        fwht_block_inplace(&mut trans, b);
        return trans;
    }
    let m = d - 1;
    let bm = m & m.wrapping_neg();
    fwht_block_inplace(&mut y[..m], bm);
    let mut rolled = vec![0.0f32; d];
    let shift = d / 2;
    for i in 0..d {
        rolled[(i + shift) % d] = y[i];
    }
    for i in 0..d {
        rolled[i] *= s2[i];
    }
    fwht_block_inplace(&mut rolled[..m], bm);
    rolled
}

fn fwht_unrotate_row(row: &[f32], s1: &[f32], s2: &[f32]) -> Vec<f32> {
    let d = row.len();
    if d <= 1 {
        return row.to_vec();
    }
    let b = d & d.wrapping_neg();
    if b == d {
        let mut y = row.to_vec();
        fwht_pow2_inplace(&mut y);
        for i in 0..d {
            y[i] *= s1[i];
        }
        return y;
    }
    if b >= 2 {
        let k = d / b;
        let mut y = row.to_vec();
        fwht_block_inplace(&mut y, b);
        for i in 0..d {
            y[i] *= s2[i];
        }
        let mut trans = vec![0.0f32; d];
        for c in 0..b {
            for r in 0..k {
                trans[r * b + c] = y[c * k + r];
            }
        }
        fwht_block_inplace(&mut trans, b);
        for i in 0..d {
            trans[i] *= s1[i];
        }
        return trans;
    }
    let m = d - 1;
    let bm = m & m.wrapping_neg();
    let mut y = row.to_vec();
    fwht_block_inplace(&mut y[..m], bm);
    for i in 0..d {
        y[i] *= s2[i];
    }
    let mut unrolled = vec![0.0f32; d];
    let shift = d / 2;
    for i in 0..d {
        unrolled[i] = y[(i + shift) % d];
    }
    fwht_block_inplace(&mut unrolled[..m], bm);
    for i in 0..d {
        unrolled[i] *= s1[i];
    }
    unrolled
}

/// Minimal IEEE-754 binary16 encoder for canonical `sub_ver = 1` SubQ4 scales/mins.
fn f32_to_f16_bits(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;
    if exp == 255 {
        return sign | 0x7c00 | if frac != 0 { 0x0200 } else { 0 };
    }
    let new_exp = exp - 127 + 15;
    if new_exp >= 31 {
        return sign | 0x7c00;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        let mant = (frac | 0x0080_0000) >> (14 - new_exp);
        return sign | (mant as u16);
    }
    sign | ((new_exp as u16) << 10) | ((frac >> 13) as u16)
}

fn f16_bits_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) & 0x8000) << 16;
    let exp = ((h >> 10) & 0x1f) as i32;
    let frac = (h & 0x03ff) as u32;
    let bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e = -14i32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (frac << 13)
    } else {
        sign | (((exp - 15 + 127) as u32) << 23) | (frac << 13)
    };
    f32::from_bits(bits)
}

/// Quantizes a `[k_tokens, dim]` float matrix into canonical `sub_ver = 1` SubQ4 nibbles + FP16 scale/min.
pub fn quantize_subq4_payload(
    tensor: &[f32],
    k_tokens: u16,
    dim: u16,
    group_size: u16,
) -> Result<LatentPlugPayload, String> {
    let k = k_tokens as usize;
    let d = dim as usize;
    if k == 0 || d == 0 || !d.is_multiple_of(2) {
        return Err(format!("invalid subq4 dimensions k={k_tokens}, dim={dim}"));
    }
    if tensor.len() != k * d {
        return Err(format!("expected {} floats, got {}", k * d, tensor.len()));
    }
    let eff_g = (group_size as usize).min(d).max(2);
    if !d.is_multiple_of(eff_g) {
        return Err(format!("dim {d} must be divisible by group_size {eff_g}"));
    }
    let n_groups = d / eff_g;
    let mut scales_le = Vec::with_capacity(k * n_groups * 2);
    let mut mins_le = Vec::with_capacity(k * n_groups * 2);
    let mut nibbles = Vec::with_capacity(k * (d / 2));

    for row in tensor.chunks_exact(d) {
        let mut q_row = vec![0u8; d];
        for (g_idx, grp) in row.chunks_exact(eff_g).enumerate() {
            let mut g_min = f32::INFINITY;
            let mut g_max = f32::NEG_INFINITY;
            for &v in grp {
                if !v.is_finite() {
                    return Err("non-finite float in subq4 tensor".into());
                }
                g_min = g_min.min(v);
                g_max = g_max.max(v);
            }
            let scale_bits = f32_to_f16_bits(((g_max - g_min) / 15.0).max(1e-6));
            let min_bits = f32_to_f16_bits(g_min);
            scales_le.extend_from_slice(&scale_bits.to_le_bytes());
            mins_le.extend_from_slice(&min_bits.to_le_bytes());
            let s_rec = f16_bits_to_f32(scale_bits).max(1e-6);
            let m_rec = f16_bits_to_f32(min_bits);
            for (j, &v) in grp.iter().enumerate() {
                q_row[g_idx * eff_g + j] = ((v - m_rec) / s_rec).round().clamp(0.0, 15.0) as u8;
            }
        }
        for pair in q_row.chunks_exact(2) {
            nibbles.push((pair[0] & 0x0f) | ((pair[1] & 0x0f) << 4));
        }
    }

    let mut data = Vec::with_capacity(4 + scales_le.len() + mins_le.len() + nibbles.len());
    data.extend_from_slice(&(eff_g as u16).to_be_bytes());
    data.extend_from_slice(&0u16.to_be_bytes());
    data.extend_from_slice(&scales_le);
    data.extend_from_slice(&mins_le);
    data.extend_from_slice(&nibbles);
    Ok(LatentPlugPayload::new(LPLG_FLAG_SUBQ4, k_tokens, dim, data))
}

/// Quantizes `[k_tokens, dim]` floats with FWHT sign-flip rotation + symmetric INT4 + 1-byte E8M0 scales (`sub_ver = 2`).
pub fn quantize_rotated_subq4_e8m0_payload(
    tensor: &[f32],
    k_tokens: u16,
    dim: u16,
    group_size: u16,
    rotation_seed: u16,
) -> Result<LatentPlugPayload, String> {
    let k = k_tokens as usize;
    let d = dim as usize;
    if k == 0 || d == 0 || !d.is_multiple_of(2) {
        return Err(format!("invalid rotated_subq4_e8m0 dimensions k={k_tokens}, dim={dim}"));
    }
    if tensor.len() != k * d {
        return Err(format!("expected {} floats, got {}", k * d, tensor.len()));
    }
    let eff_g = (group_size as usize).min(d).max(2);
    if !d.is_multiple_of(eff_g) {
        return Err(format!("dim {d} must be divisible by group_size {eff_g}"));
    }
    let n_groups = d / eff_g;
    let (s1, s2) = fwht_signs(d, rotation_seed);

    let mut scales_e8m0 = Vec::with_capacity(k * n_groups);
    let mut nibbles = Vec::with_capacity(k * (d / 2));

    for row in tensor.chunks_exact(d) {
        if row.iter().any(|v| !v.is_finite()) {
            return Err("non-finite float in rotated_subq4_e8m0 tensor".into());
        }
        let rot = fwht_rotate_row(row, &s1, &s2);
        let mut q_u = vec![0u8; d];
        for (g_idx, grp) in rot.chunks_exact(eff_g).enumerate() {
            let max_abs = grp.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
            if max_abs <= 0.0 {
                scales_e8m0.push(127u8);
                for j in 0..eff_g {
                    q_u[g_idx * eff_g + j] = 8;
                }
                continue;
            }
            let e_hi = (max_abs / 7.0).max(2.0f32.powi(-126)).log2().ceil();
            let e_lo = e_hi - 1.0;
            let s_hi = e_hi.exp2();
            let s_lo = e_lo.exp2();
            let mse_hi: f32 = grp
                .iter()
                .map(|&v| {
                    let q = (v / s_hi).round().clamp(-8.0, 7.0);
                    let diff = q * s_hi - v;
                    diff * diff
                })
                .sum();
            let mse_lo: f32 = grp
                .iter()
                .map(|&v| {
                    let q = (v / s_lo).round().clamp(-8.0, 7.0);
                    let diff = q * s_lo - v;
                    diff * diff
                })
                .sum();
            let (e_best, s_best) = if mse_lo < mse_hi { (e_lo, s_lo) } else { (e_hi, s_hi) };
            scales_e8m0.push((e_best + 127.0).clamp(0.0, 254.0) as u8);
            for (j, &v) in grp.iter().enumerate() {
                let q = (v / s_best).round().clamp(-8.0, 7.0);
                q_u[g_idx * eff_g + j] = (q + 8.0).clamp(0.0, 15.0) as u8;
            }
        }
        for pair in q_u.chunks_exact(2) {
            nibbles.push((pair[0] & 0x0f) | ((pair[1] & 0x0f) << 4));
        }
    }

    let mut data = Vec::with_capacity(4 + scales_e8m0.len() + nibbles.len());
    data.extend_from_slice(&(eff_g as u16).to_be_bytes());
    data.extend_from_slice(&rotation_seed.to_be_bytes());
    data.extend_from_slice(&scales_e8m0);
    data.extend_from_slice(&nibbles);
    Ok(LatentPlugPayload::new_v2(
        LPLG_FLAG_ROTATED_SUBQ4_E8M0,
        k_tokens,
        dim,
        data,
    ))
}

/// Dequantizes a `sub_ver = 2` FWHT-rotated E8M0 SubQ4 payload back into `[k_tokens * dim]` floats.
pub fn dequantize_rotated_subq4_e8m0_payload(payload: &LatentPlugPayload) -> Result<Vec<f32>, String> {
    if payload.sub_ver < LPLG_SUB_VERSION_V2 || (payload.quant_flags & LPLG_FLAG_ROTATED_SUBQ4_E8M0) == 0 {
        return Err("payload is not rotated_subq4_e8m0 v2".into());
    }
    if payload.data.len() < 4 {
        return Err("truncated rotated_subq4_e8m0 metadata".into());
    }
    let group_size = u16::from_be_bytes([payload.data[0], payload.data[1]]) as usize;
    let rot_seed = u16::from_be_bytes([payload.data[2], payload.data[3]]);
    let k = payload.k_tokens as usize;
    let d = payload.dim as usize;
    if k == 0 || d == 0 || group_size == 0 || !d.is_multiple_of(group_size) || !d.is_multiple_of(2) {
        return Err(format!("invalid rotated_subq4_e8m0 dims k={k} d={d} g={group_size}"));
    }
    let n_groups = d / group_size;
    let scales_len = k * n_groups;
    let nib_len = k * (d / 2);
    let expected = 4 + scales_len + nib_len;
    if payload.data.len() != expected {
        return Err(format!(
            "corrupt rotated_subq4_e8m0 payload size: {} != {}",
            payload.data.len(),
            expected
        ));
    }
    let scales = &payload.data[4..4 + scales_len];
    let nibs = &payload.data[4 + scales_len..];
    let (s1, s2) = fwht_signs(d, rot_seed);
    let mut out = Vec::with_capacity(k * d);

    for r in 0..k {
        let mut rot_row = vec![0.0f32; d];
        let row_nibs = &nibs[r * (d / 2)..(r + 1) * (d / 2)];
        let row_scales = &scales[r * n_groups..(r + 1) * n_groups];
        for (p_idx, &b) in row_nibs.iter().enumerate() {
            let q0 = ((b & 0x0f) as f32) - 8.0;
            let q1 = (((b >> 4) & 0x0f) as f32) - 8.0;
            let c0 = p_idx * 2;
            let c1 = c0 + 1;
            let s0 = (row_scales[c0 / group_size] as f32 - 127.0).exp2();
            let s1_sc = (row_scales[c1 / group_size] as f32 - 127.0).exp2();
            rot_row[c0] = q0 * s0;
            rot_row[c1] = q1 * s1_sc;
        }
        let unrot = fwht_unrotate_row(&rot_row, &s1, &s2);
        if unrot.iter().any(|v| !v.is_finite()) {
            return Err("non-finite dequantized values in rotated_subq4_e8m0".into());
        }
        out.extend_from_slice(&unrot);
    }
    Ok(out)
}

/// Projects bounded context text into a deterministic `[k_tokens, dim]` normalized tensor and encodes
/// a valid canonical `LPLG` payload (`sub_ver = 2` FWHT/E8M0 by default, or `sub_ver = 1` SubQ4).
pub fn encode_context_projection_plug(
    text: &str,
    k_tokens: u16,
    dim: u16,
    group_size: u16,
    use_v2: bool,
) -> Result<LatentPlugPayload, String> {
    let k = k_tokens as usize;
    let d = dim as usize;
    if k == 0 || d == 0 {
        return Err("projection plug requires positive k_tokens and dim".into());
    }
    let mut tensor = vec![0.0f32; k * d];
    let bytes = text.as_bytes();
    let stride = (bytes.len() / k).max(1);
    for r in 0..k {
        let start = (r * stride).min(bytes.len());
        let end = if r + 1 == k {
            bytes.len()
        } else {
            ((r + 1) * stride).min(bytes.len())
        };
        let slice = &bytes[start..end];
        if slice.is_empty() {
            tensor[r * d] = 1.0;
            continue;
        }
        for (pos, w) in slice.windows(3.min(slice.len())).enumerate() {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (pos as u64);
            for &b in w {
                h ^= b as u64;
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            let col = (h as usize) % d;
            let sign = if ((h >> 63) & 1) == 0 { 1.0f32 } else { -1.0f32 };
            tensor[r * d + col] += sign;
        }
        let row = &mut tensor[r * d..(r + 1) * d];
        let norm = row.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 1e-6 {
            for v in row.iter_mut() {
                *v /= norm;
            }
        } else {
            row[0] = 1.0;
        }
    }
    if use_v2 {
        quantize_rotated_subq4_e8m0_payload(&tensor, k_tokens, dim, group_size, 42)
    } else {
        quantize_subq4_payload(&tensor, k_tokens, dim, group_size)
    }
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

    #[test]
    fn sub_ver_2_fwht_e8m0_roundtrips_and_sub_ver_1_remains_compatible() {
        // Test power-of-2 dim=64 and non-power-of-2 dim=48 (group_size=16) with channel outliers.
        for &(k, dim, group_size) in &[(4u16, 64u16, 32u16), (2u16, 48u16, 16u16)] {
            let mut input = vec![0.0f32; (k * dim) as usize];
            for r in 0..k as usize {
                for c in 0..dim as usize {
                    input[r * dim as usize + c] = if c == 3 {
                        12.0 * (r as f32 + 1.0)
                    } else {
                        ((r * 7 + c * 3) as f32).sin() * 0.6
                    };
                }
            }
            let payload = quantize_rotated_subq4_e8m0_payload(&input, k, dim, group_size, 42).unwrap();
            assert_eq!(payload.sub_ver, LPLG_SUB_VERSION_V2);
            assert_eq!(payload.quant_flags, LPLG_FLAG_ROTATED_SUBQ4_E8M0);
            let frame = encode_latent_plug(&payload, false).unwrap();
            let decoded_payload = decode_latent_plug(&frame).unwrap();
            assert_eq!(decoded_payload, payload);

            let restored = dequantize_rotated_subq4_e8m0_payload(&decoded_payload).unwrap();
            assert_eq!(restored.len(), input.len());
            let mut dot = 0.0f64;
            let mut n1 = 0.0f64;
            let mut n2 = 0.0f64;
            for (&a, &b) in input.iter().zip(restored.iter()) {
                dot += (a as f64) * (b as f64);
                n1 += (a as f64) * (a as f64);
                n2 += (b as f64) * (b as f64);
            }
            let cos = dot / (n1.sqrt() * n2.sqrt());
            assert!(cos > 0.96, "cosine similarity too low for ({k},{dim}): {cos}");
        }

        // Flag LPLG_FLAG_ROTATED_SUBQ4_E8M0 must require sub_ver >= 2.
        let invalid = LatentPlugPayload::new(LPLG_FLAG_ROTATED_SUBQ4_E8M0, 2, 32, vec![0; 4]);
        assert!(encode_latent_plug(&invalid, false).is_err());

        // Projection helper generates valid canonical v1 SubQ4 & v2 Rotated E8M0 frames.
        let v1_proj = encode_context_projection_plug("fn verify_token() { pass }", 4, 64, 32, false).unwrap();
        assert_eq!(v1_proj.sub_ver, LPLG_SUB_VERSION);
        assert_eq!(v1_proj.quant_flags, LPLG_FLAG_SUBQ4);
        assert_eq!(v1_proj.data.len(), 4 + 4 * 2 * 2 + 4 * 2 * 2 + 4 * 32);

        let v2_proj = encode_context_projection_plug("fn verify_token() { pass }", 4, 64, 32, true).unwrap();
        assert_eq!(v2_proj.sub_ver, LPLG_SUB_VERSION_V2);
        let v2_frame = encode_latent_plug(&v2_proj, false).unwrap();
        let v2_dec = decode_latent_plug(&v2_frame).unwrap();
        assert_eq!(dequantize_rotated_subq4_e8m0_payload(&v2_dec).unwrap().len(), 256);
    }
}
