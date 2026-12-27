//! Reserved workspace for a separate protocol.
//! These controls describe an unassigned wire format. They do not select a codec, allocate a session, emit audio or consume received samples.
//! Encoder and Decoder placeholders remain independent of the current protocol controls. Opening either view leaves any existing receiver state intact. No reserved identifier is written into a current protocol frame.
//! Native start, stop and export controls are disabled until a concrete codec and session owner are connected. The displayed unassigned fields are not editable settings and are not persisted as an invented protocol definition.

use crate::gui::Frame;

pub fn transmit(frame: &mut Frame<'_>) {
    frame.label("NEW PROTOCOL / ENCODER");
    frame.readout("Protocol identifier", "Unassigned");
    frame.readout("Wire version", "Unassigned");
    frame.readout("Framing", "Unassigned");
    frame.readout("Modulation", "Unassigned");
    frame.readout("Error correction", "Unassigned");
    frame.readout("Payload limit", "Unassigned");
    frame.separator();

    frame.begin_disabled(true);
    frame.button("Generate new protocol");
    frame.button("Transmit new protocol");
    frame.button("Export new protocol");
    frame.end_disabled();

    frame.hint("Protocol not configured.");
}

pub fn receive(frame: &mut Frame<'_>) {
    frame.label("NEW PROTOCOL / DECODER");
    frame.readout("Protocol identifier", "Unassigned");
    frame.readout("Acquisition", "Unassigned");
    frame.readout("Frame validation", "Unassigned");
    frame.readout("Acknowledgments", "Unassigned");
    frame.readout("Decoder state", "Unavailable");
    frame.separator();

    frame.begin_disabled(true);
    frame.button("Start new decoder");
    frame.button("Stop new decoder");
    frame.button("Export new reception");
    frame.end_disabled();

    frame.hint("Protocol not configured.");
}