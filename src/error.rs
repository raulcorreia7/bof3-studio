// SPDX-License-Identifier: LicenseRef-MITNC-1.0
//! Typed errors for configuration parsing, CLI bind validation, and singleflight disc reads.

use std::net::SocketAddr;

use thiserror::Error;

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum Parse {
    #[error("invalid COOP/COEP mode {value:?}; expected auto, on, or off")]
    InvalidCoopCoepMode { value: String },
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum Bind {
    #[error("--public-bind must differ from --bind ({addr})")]
    Collision { addr: SocketAddr },
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum DiscRead {
    #[error("singleflight block read aborted")]
    Aborted,
    #[error("{message}")]
    Io { message: String },
}
