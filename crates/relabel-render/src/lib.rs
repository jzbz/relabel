//! The label document, and the rasteriser that turns it into dots.
//!
//! Takes a label - text, barcodes, 2D codes, images, rules - and produces a
//! 1-bit [`BitPlane`](relabel_proto::BitPlane) at a stated dot pitch. It knows
//! a [`Target`] and nothing else about the destination: no model, no transport,
//! no toolkit. Rotation for a printer whose head lies along the short axis
//! happens at the protocol boundary, not here.
//!
//! Nothing in this crate is async and nothing does I/O beyond reading bytes a
//! caller hands it.

pub mod artwork;
pub mod barcode;
pub mod bind;
pub mod calibration;
pub mod canvas;
pub mod code2d;
pub mod coverage;
pub mod datetime;
pub mod document;
pub mod error;
pub mod greymap;
pub mod halftone;
pub mod media;
pub mod preflight;
pub mod preview;
pub mod rasterise;
pub mod srgb;
mod svg;
pub mod target;
pub mod template;
pub mod text;

pub use barcode::{BarcodeError, Symbology};
pub use bind::{BindError, Bindings, Table, bind, uses_clock};
pub use canvas::Canvas;
pub use document::{Element, ElementOrRaw, Ink, Label, LoadError};
pub use error::RenderError;
pub use greymap::GreyMap;
pub use halftone::{BinariseOpts, Halftone, Zone, binarise};
pub use media::{Bounds, GeometryFault, Keepout, Outline, RepeatPlan};
pub use preflight::{Issue, IssueKind, Preflight, Severity, preflight, preflight_preview};
pub use rasterise::{
    Failure, RenderReport, local_size, rasterise, rasterise_plane, rasterise_preview, zone_table,
};
pub use target::{Dpmm, Target};
