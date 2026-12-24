//! Laertes Triangle Protocol (**LTP v2 / Laertes-Dreieck v3**) & Zero-Loss Orchestration Pipeline.
//!
//! Connects a stateful high-context `Orchestrator` with stateless low-context local specialists
//! (`Utis` privacy shield, `Telemach` header-aware slot code surgeon, `Nostos` transactional AST &
//! deterministic tool hand) and optional `CloudWorker` single-slot escalations over SHA-256
//! integrity-checked binary framing and a crash-safe Merkle journal.

pub mod ast_patch;
pub mod backend;
pub mod dag;
pub mod escalation;
pub mod gate;
pub mod finish;
pub mod handoff;
pub mod metrics;
pub mod pipeline;
pub mod proof;
pub mod protocol;
pub mod repair;
pub mod roles;
pub mod router;
pub mod slots;
pub mod store;
pub mod swift;
