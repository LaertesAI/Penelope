//! The shared core of Penelope.
//!
//! The core holds every rule that the command line and the desktop must agree on: settings, sessions, provider
//! tables, model calls, the tool gate, clusters, memory, cost and the device paths. Workflows move here in a later
//! change. It draws nothing and imports no user interface crate. The command line keeps `main`, `tui`, `input` and `update`; a desktop frontend
//! talks to the same public functions over its own layer.
//!
//! The public surface is the modules below. Everything a frontend needs is a plain Rust function, a Serde type or a
//! JSON value.

// The default settings are one json! literal with more keys than the default macro recursion allows.
#![recursion_limit = "256"]

pub mod access;
pub mod acp;
pub mod advise;
pub mod agentfiles;
pub mod agents;
pub mod api;
pub mod apps;
pub mod attach;
pub mod audit;
pub mod auth;
pub mod autoroute;
pub mod backend;
pub mod board;
pub mod brain;
pub mod brief;
pub mod calibrate;
pub mod clarify;
pub mod cloud;
pub mod clusters;
pub mod compact;
pub mod histconv;
pub mod hooks;
pub mod checker;
pub mod claudecli;
pub mod config;
pub mod cron;
pub mod context;
pub mod create;
pub mod cost;
pub mod crew;
pub mod cursor;
pub mod datatable;
pub mod doctor;
pub mod eurykleia;
pub mod deepresearch;
pub mod eval;
pub mod factories;
pub mod refine;
pub mod repeats;
pub mod skillcare;
pub mod skilluse;
pub mod skillworth;
pub mod files;
pub mod forge;
pub mod fslock;
pub mod runtime_ignore;
pub mod gates;
pub mod git;
pub mod graph;
pub mod inbox;
pub mod jobs;
pub mod llm;
pub mod llmstream;
pub mod streammask;
pub mod loom;
pub mod lsp;
pub mod mcp;
pub mod mcpauth;
pub mod mcpclient;
pub mod mcpmem;
pub mod mcpserv;
pub mod mcpvet;
pub mod memory;
pub mod mitos;
pub mod mitosbridge;
pub mod mode;
pub mod modes;
pub mod mods;
pub mod net;
pub mod notes;
pub mod orch;
pub mod platform;
pub mod panel;
pub mod permissions;
pub mod pii;
pub mod marketplace;
pub mod plugins;
pub mod privacy_bench;
pub mod privacy;
pub mod proof;
pub mod providers;
pub mod ask;
pub mod research;
pub mod route;
pub mod scout;
pub mod scrape;
pub mod screen;
pub mod search;
pub mod server;
pub mod sessindex;
pub mod sessions;
pub mod setup;
pub mod skills;
pub mod spec;
pub mod startup;
pub mod tasks;
pub mod theme;
pub mod timing;
pub mod tools;
pub mod toolscan;
pub mod toolsearch;
pub mod vet;
pub mod weak;
pub mod workflows;
pub mod work;
