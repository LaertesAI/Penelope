//! Content-addressed artifact store (`.penelope/triangle/blobs/`) and
//! crash-safe Merkle-linked append-only LTP journal (`journal.ltp`).

use crate::brief::sha256_hex;
use crate::triangle::protocol::{
    decode_packet, encode_packet, is_sha256_hex, ContextRef, KnowledgePacket, MsgKind,
    MAX_FRAME_BYTES,
};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static BLOB_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn ensure_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing symlink path in triangle store: {}", path.display()))
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

fn is_os_temp_ancestor(path: &Path) -> bool {
    let td = std::env::temp_dir();
    (td != path && td.starts_with(path)) || matches!(path.to_str(), Some("/" | "/var" | "/tmp"))
}

fn check_ancestors_no_symlink(base: &Path) -> Result<(), String> {
    for anc in base.ancestors() {
        if anc.as_os_str().is_empty() {
            break;
        }
        if is_os_temp_ancestor(anc) {
            continue;
        }
        ensure_not_symlink(anc)?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root: PathBuf,
    blobs_dir: PathBuf,
}

impl ArtifactStore {
    pub fn open(root: &Path) -> Result<Self, String> {
        check_ancestors_no_symlink(root)?;
        let blobs_dir = root.join("blobs");
        fs::create_dir_all(&blobs_dir)
            .map_err(|e| format!("create triangle store {}: {e}", blobs_dir.display()))?;
        ensure_not_symlink(root)?;
        ensure_not_symlink(&blobs_dir)?;
        Ok(Self {
            root: root.to_path_buf(),
            blobs_dir,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn journal(&self) -> LtpJournal {
        LtpJournal {
            path: self.root.join("journal.ltp"),
        }
    }

    /// Stores bytes content-addressed by SHA-256 hex, deduplicating identical blobs atomically.
    pub fn put(&self, kind: &str, label: &str, data: &[u8]) -> Result<ContextRef, String> {
        let hash = sha256_hex(data);
        let target = self.blobs_dir.join(&hash);
        ensure_not_symlink(&target)?;
        if !target.exists() {
            let seq = BLOB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = self.blobs_dir.join(format!(".tmp-{}-{seq}-{hash}", std::process::id()));
            {
                let mut f = File::create(&tmp)
                    .map_err(|e| format!("create temp blob {}: {e}", tmp.display()))?;
                f.write_all(data)
                    .map_err(|e| format!("write temp blob: {e}"))?;
                f.sync_all()
                    .map_err(|e| format!("sync temp blob: {e}"))?;
            }
            fs::rename(&tmp, &target)
                .map_err(|e| format!("rename blob {}: {e}", target.display()))?;
        }
        Ok(ContextRef {
            hash,
            kind: kind.to_string(),
            label: label.to_string(),
            byte_len: data.len(),
        })
    }

    /// Retrieves and verifies a content-addressed blob by its 64-hex SHA-256 digest.
    pub fn get(&self, hash: &str) -> Result<Vec<u8>, String> {
        if !is_sha256_hex(hash) {
            return Err(format!("invalid blob hash: {hash}"));
        }
        let target = self.blobs_dir.join(hash);
        let meta = fs::symlink_metadata(&target)
            .map_err(|e| format!("stat blob {hash}: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink blob: {}", target.display()));
        }
        let bytes = fs::read(&target).map_err(|e| format!("read blob {hash}: {e}"))?;
        if sha256_hex(&bytes) != hash {
            return Err(format!("blob integrity mismatch for {hash}"));
        }
        Ok(bytes)
    }
}

#[derive(Debug, Clone)]
pub struct LtpJournal {
    path: PathBuf,
}

impl LtpJournal {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The lock file `journal.ltp.lock` next to the journal, shared by `append` and `replay_and_recover`.
    fn lock(&self) -> Result<crate::fslock::Lock, String> {
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let name = format!("{}.lock", self.path.file_name().and_then(|n| n.to_str()).unwrap_or("journal.ltp"));
        crate::fslock::Lock::take(dir, &name)
    }

    pub fn append(&self, kind: MsgKind, packet: &KnowledgePacket, urgent: bool) -> Result<(), String> {
        ensure_not_symlink(&self.path)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("journal dir: {e}"))?;
        }
        let frame = encode_packet(kind, packet, urgent)?;
        // Length prefix and frame go out in one write under the journal lock: two writers (or a writer and
        // `replay_and_recover`) can no longer interleave records or truncate a record that is still being written.
        let mut record = Vec::with_capacity(4 + frame.len());
        record.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        record.extend_from_slice(&frame);
        let _lock = self.lock()?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open journal {}: {e}", self.path.display()))?;
        f.write_all(&record)
            .and_then(|_| f.sync_data())
            .map_err(|e| format!("write journal {}: {e}", self.path.display()))?;
        Ok(())
    }

    /// Replays all complete valid frames from `journal.ltp`. If a crash left a torn trailing record
    /// at EOF, truncates back to the last valid offset; rejects mid-log corruption.
    pub fn replay_and_recover(&self) -> Result<Vec<(MsgKind, KnowledgePacket)>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        ensure_not_symlink(&self.path)?;
        let _lock = self.lock()?;
        let raw = fs::read(&self.path).map_err(|e| format!("read journal: {e}"))?;
        let mut pos = 0usize;
        let mut out = Vec::new();
        let mut truncate_to = None;

        while pos < raw.len() {
            if raw.len() - pos < 4 {
                truncate_to = Some(pos);
                break;
            }
            let frame_len =
                u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
            if frame_len == 0 || frame_len > MAX_FRAME_BYTES + 64 {
                return Err(format!("corrupt journal record length {frame_len} at offset {pos}"));
            }
            if raw.len() - (pos + 4) < frame_len {
                // Torn trailing frame after abrupt crash -> safe truncation to last complete offset
                truncate_to = Some(pos);
                break;
            }
            let frame_slice = &raw[pos + 4..pos + 4 + frame_len];
            let decoded = decode_packet(frame_slice)
                .map_err(|e| format!("corrupt journal record at offset {pos}: {e}"))?;
            out.push(decoded);
            pos += 4 + frame_len;
        }

        if let Some(valid_len) = truncate_to {
            let f = OpenOptions::new()
                .write(true)
                .open(&self.path)
                .map_err(|e| format!("truncate journal: {e}"))?;
            f.set_len(valid_len as u64)
                .and_then(|_| f.sync_all())
                .map_err(|e| format!("set_len journal: {e}"))?;
        }
        Ok(out)
    }

    /// Verifies Merkle `parent_hash -> content_hash` lineage continuity per `task_id`.
    pub fn verify_lineage(entries: &[(MsgKind, KnowledgePacket)]) -> Result<(), String> {
        let mut last_hash_by_task: HashMap<&str, &str> = HashMap::new();
        for (_, pkt) in entries {
            pkt.validate()?;
            if pkt.hop_index > 0 {
                if let Some(prev) = last_hash_by_task.get(pkt.task_id.as_str()) {
                    if pkt.parent_hash.as_deref() != Some(*prev) {
                        return Err(format!(
                            "broken Merkle lineage on task {} hop {}: expected parent {}, got {:?}",
                            pkt.task_id, pkt.hop_index, prev, pkt.parent_hash
                        ));
                    }
                }
            }
            last_hash_by_task.insert(pkt.task_id.as_str(), pkt.content_hash.as_str());
        }
        Ok(())
    }

    pub fn byte_len(&self) -> u64 {
        fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }

    /// Counts complete valid length-prefixed records in a single streaming pass without decoding payloads twice.
    pub fn count(&self) -> Result<usize, String> {
        let mut f = match File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return Ok(0),
        };
        let end = f.seek(SeekFrom::End(0)).unwrap_or(0);
        if end == 0 {
            return Ok(0);
        }
        f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        let mut n = 0usize;
        let mut pos = 0u64;
        let mut len_buf = [0u8; 4];
        while pos + 4 <= end {
            if std::io::Read::read_exact(&mut f, &mut len_buf).is_err() {
                break;
            }
            let frame_len = u32::from_be_bytes(len_buf) as u64;
            if frame_len == 0 || frame_len > (MAX_FRAME_BYTES as u64) + 64 || pos + 4 + frame_len > end {
                break;
            }
            f.seek(SeekFrom::Current(frame_len as i64)).map_err(|e| e.to_string())?;
            pos += 4 + frame_len;
            n += 1;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_store(tag: &str) -> (PathBuf, ArtifactStore) {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("penelope-triangle-store-{tag}-{nanos}"));
        let store = ArtifactStore::open(&dir).unwrap();
        (dir, store)
    }

    #[test]
    fn content_addressed_dedup_integrity_and_path_traversal_guard() {
        let (dir, store) = temp_store("dedup");
        let data = b"fn answer() -> usize { 42 }\n";
        let r1 = store.put("code", "lib.rs", data).unwrap();
        let r2 = store.put("code", "lib_copy.rs", data).unwrap();
        assert_eq!(r1.hash, r2.hash);
        assert_eq!(store.get(&r1.hash).unwrap(), data);

        // Path traversal / non-hex hash rejected
        assert!(store.get("../etc/passwd").is_err());
        assert!(store.get(&"z".repeat(64)).is_err());

        // Blob tampering detected on read
        let blob_path = dir.join("blobs").join(&r1.hash);
        fs::write(&blob_path, b"tampered").unwrap();
        assert!(store.get(&r1.hash).unwrap_err().contains("integrity mismatch"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_appends_never_interleave_records() {
        let (dir, store) = temp_store("concurrent");
        let j = store.journal();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let j = j.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        let p = KnowledgePacket::new(format!("t{t}"), 0, 6, "utis", "orchestrator", None, json!({"t": t, "i": i, "pad": "x".repeat(300)}));
                        j.append(MsgKind::TaskDispatch, &p, false).unwrap();
                    }
                })
            })
            .collect();
        for h in threads {
            h.join().unwrap();
        }
        assert_eq!(j.replay_and_recover().unwrap().len(), 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edited_payload_with_old_content_hash_is_rejected() {
        let mut p = KnowledgePacket::new("t1", 0, 6, "utis", "orchestrator", None, json!({"step": 0}));
        p.validate().unwrap();
        p.payload = json!({"step": 0, "injected": true});
        assert!(p.validate().unwrap_err().contains("does not match payload"));
        assert!(LtpJournal::verify_lineage(&[(MsgKind::TaskDispatch, p)]).is_err());
    }

    #[test]
    fn journal_merkle_lineage_torn_tail_recovery_and_midlog_corruption() {
        let (dir, store) = temp_store("journal");
        let j = store.journal();
        let p0 = KnowledgePacket::new("t1", 0, 6, "utis", "orchestrator", None, json!({"step": 0}));
        let p1 = KnowledgePacket::new(
            "t1",
            1,
            6,
            "orchestrator",
            "telemach",
            Some(p0.content_hash.clone()),
            json!({"step": 1}),
        );
        j.append(MsgKind::TaskDispatch, &p0, false).unwrap();
        j.append(MsgKind::DiffProposal, &p1, false).unwrap();

        let entries = j.replay_and_recover().unwrap();
        assert_eq!(entries.len(), 2);
        LtpJournal::verify_lineage(&entries).unwrap();

        // Simulate crash mid-write of a 3rd trailing record -> recovered cleanly back to 2 records
        let valid_size = j.byte_len();
        let mut f = OpenOptions::new().append(true).open(j.path()).unwrap();
        f.write_all(&200u32.to_be_bytes()).unwrap();
        f.write_all(b"partial-crash-bytes").unwrap();
        drop(f);

        let recovered = j.replay_and_recover().unwrap();
        assert_eq!(recovered.len(), 2);
        assert_eq!(j.byte_len(), valid_size);

        // Broken lineage caught explicitly
        let mut bad_p1 = p1.clone();
        bad_p1.parent_hash = Some("0".repeat(64));
        assert!(LtpJournal::verify_lineage(&[(MsgKind::TaskDispatch, p0.clone()), (MsgKind::DiffProposal, bad_p1)]).is_err());

        // Corrupt a byte inside the first record -> mid-log error (must NOT truncate silently)
        let mut bytes = fs::read(j.path()).unwrap();
        let mid = bytes.len() / 3;
        bytes[mid] ^= 0xff;
        fs::write(j.path(), &bytes).unwrap();
        assert!(j.replay_and_recover().is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
