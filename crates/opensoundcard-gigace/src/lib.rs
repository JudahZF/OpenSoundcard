//! GigaACE-specific OpenSoundcard integration.

pub mod analysis;
pub mod capture;
pub use opensoundcard_allen_heath::gigaace as decoder;
pub use opensoundcard_allen_heath::stagebox_identity;
