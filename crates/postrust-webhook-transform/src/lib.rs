//! Hasura's REST connectors, `request_transform` and `response_transform`:
//! templates that change the request a webhook is sent, and what its answer is
//! read as.
//!
//! What `postrust-actions` and `postrust-events` share, so that a URL a
//! template made is checked by one set of rules in both. Each has
//! [`RequestTransform`] and [`ResponseTransform`] in its own API. The rest is
//! for the plugin:
//!
//! 1. [`Request::compile`] and [`Response::compile`] parse the templates, when
//!    the server starts;
//! 2. [`Request::apply`] makes an [`Outgoing`] request of a [`Call`];
//! 3. [`Response::apply`] makes the answer of what came back.
//!
//! When a response is transformed, and what a failure leads to, is the
//! plugin's: Hasura has it one way for actions and another for events.
//!
//! No error here has a value in it, of the data, a URL or a header.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod headers;
pub mod metadata;
mod transform;

pub use headers::{is_framing, plain};
pub use postrust_kriti::Error as TemplateError;
pub use transform::{
    Call, Failure, Invalid, Outgoing, Request, RequestTransform, Response, ResponseTransform, Sent,
};

/// The README's example compiles.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
