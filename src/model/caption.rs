//! Values of [`CaptionService::standard`](crate::CaptionService::standard).
//!
//! Each constant is one standard the parser can report, and [`ALL`] lists
//! every one of them. A future version may add standards, so treat one you do
//! not recognize as an unknown caption service.
//!
//! ```
//! use mediaprobe::{caption, AnalysisDetails};
//!
//! fn has_digital_captions(details: &AnalysisDetails) -> bool {
//!     details
//!         .caption_services
//!         .iter()
//!         .any(|service| service.standard == caption::CEA_708)
//! }
//! # assert!(!has_digital_captions(&AnalysisDetails::default()));
//! ```

/// Line-21 analog captions (CEA-608), carried in the video bitstream. The
/// service number is the caption channel, 1 to 4.
pub const CEA_608: &str = "CEA-608";
/// Digital television captions (CEA-708), carried in the video bitstream.
/// The service number is the caption service, 1 to 63.
pub const CEA_708: &str = "CEA-708";

/// Every standard above, in declaration order.
pub const ALL: &[&str] = &[CEA_608, CEA_708];

#[cfg(test)]
mod tests {
    use super::ALL;

    #[test]
    fn standards_are_distinct() {
        let mut seen = std::collections::HashSet::new();
        for standard in ALL {
            assert!(seen.insert(*standard), "duplicate standard {standard}");
        }
    }
}
