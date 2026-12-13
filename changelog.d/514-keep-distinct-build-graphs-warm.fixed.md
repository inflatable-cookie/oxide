Wait for a busy checkout build's slot only when its active Cargo graph matches, so distinct concurrent builds can keep their own warm intermediates.
