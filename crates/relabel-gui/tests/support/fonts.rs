//! The one face every GUI test lays its text out in.
//!
//! Many tests here are stated in exact pixels - the view's 709 × 525, a pan of
//! 411, the width at which the density row wraps - and every one of those
//! figures comes from text: the pane is as wide as its widest line, the status
//! line as tall as two lines of the face. Slint takes that face from the
//! machine, as the face behind system-ui, so the same test measured something
//! different on every machine. With DejaVu Sans alone, which is probably what
//! an Ubuntu runner has (inferred from its image's package lists, not seen on
//! one), six tests failed on a view of 705 × 527; with no fonts at all
//! twenty-four failed, three of them panicking inside Slint's software
//! renderer, which unwraps a font lookup. CoreText and DirectWrite pick other
//! faces again.
//!
//! So the tests bring their own: Adwaita Sans, the face Slint took for
//! system-ui where the figures were measured (DefaultWindow in ui/shell.slint
//! records its 15 px line), with system fonts switched off, so a run measures
//! the same on every machine and every assertion keeps the meaning it was
//! written with. The application is not
//! touched: it keeps the platform's own system-ui face, and the Slint feature
//! this needs is enabled only for tests (see relabel-gui's dev-dependencies).
//! The cost is that no test now sees layout under a real platform face; the
//! slack DefaultWindow leaves for other fonts is a judgement no test checks.
//!
//! `fonts/AdwaitaSans-Regular-subset.ttf` is a subset of GNOME's adwaita-fonts
//! 51.0, with both of its axes kept so the panes' weight-600 headings are drawn
//! as on the desktop; its provenance and licence are in THIRD-PARTY.md, under
//! Fonts. With system fonts off a character the subset lacks has no fallback
//! and measures as nothing, so text a test lays out must stay inside it: ASCII,
//! Latin-1, Latin Extended-A, general punctuation, arrows, mathematical
//! operators, geometric shapes and the check marks.

use slint::fontique_012::fontique::{self, GenericFamily};
use std::sync::Arc;

const FACE: &[u8] = include_bytes!("../fonts/AdwaitaSans-Regular-subset.ttf");

/// Hand Slint a collection holding only the bundled face, as every generic
/// family a `.slint` file or Slint's own widgets can ask for. Call it on the
/// test's thread before the platform is set: Slint reads the collection when
/// the platform creates its context, and refuses one afterwards, which this
/// turns into a panic rather than a test measuring the machine's fonts.
pub fn bundled_fonts() {
    let mut collection = fontique::Collection::new(fontique::CollectionOptions {
        shared: true,
        system_fonts: false,
    });
    let fonts = collection.register_fonts(fontique::Blob::new(Arc::new(FACE)), None);
    assert!(!fonts.is_empty(), "the bundled test face parses");
    // System UI first: Slint 1.19 asks for it before sans-serif.
    for generic in [
        GenericFamily::SystemUi,
        GenericFamily::SansSerif,
        GenericFamily::UiSansSerif,
        GenericFamily::Monospace,
    ] {
        collection.set_generic_families(generic, fonts.iter().map(|(family, _)| *family));
    }
    slint::fontique_012::set_shared_collection(collection)
        .expect("the bundled face is supplied before this thread's platform exists");
}
