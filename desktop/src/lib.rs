//! model-gateway's desktop app: the operator's panel as a native window, on the owner's toolkit
//! (markdown-shared-rs), over the panel's core in the server's crate (`model_gateway::panel`).
//!
//! `app` holds the state and what it does; `paint` and `pages` draw it; `window` is the toolkit's
//! host around it; `work` runs the core's calls; `conf` is the operator's settings file and
//! `settings` its page.

pub mod app;
pub mod conf;
pub mod key_models;
pub mod local;
pub mod pages;
pub mod paint;
pub mod settings;
pub mod setup;
pub mod studio;
pub mod ui;
pub mod update;
pub mod window;
pub mod work;
