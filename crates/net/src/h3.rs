//! HTTP/3 client implementation (M10).
//!
//! Modules:
//! - quic: quinn integration, transport params spoof
//! - qpack: QPACK codec
//! - session: H3 session, control/request streams
//! - client: one-shot H3 round-trip (backs the `Alt-Svc` upgrade in `crate::client`)

#[cfg(feature = "quinn-glue")]
pub mod bsl_session;
pub mod client;
pub mod pool;
pub mod qpack;
pub mod quic;
#[cfg(feature = "m4-tls")]
pub mod quic_hello;
#[cfg(feature = "m4-tls")]
pub mod resume;
pub mod session;

pub use client::{h3_request_for, h3_roundtrip, to_h1_response, H3Outcome};
pub use qpack::{QpackDecoder, QpackEncoder, QpackHeaderTable, QpackStaticTable};
pub use quic::{
    QuicConfig, QuicConnection, QuicTransport, TransportParams, QUINN_REMOTE_CID_LIMIT,
};
#[cfg(feature = "m4-tls")]
pub use quic_hello::{
    molded_quic_client_hello, molded_quic_client_hello_with_params, ChromeQuicTransportParams,
};
pub use session::{H3Error, H3Request, H3Response, H3Session, H3StreamType, SettingId, Settings};
