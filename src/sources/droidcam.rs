pub fn unavailable_message(name: &str) -> String {
    format!(
        "{name}: activate the DroidCam OBS virtual camera first, then select the V4L2 camera entry."
    )
}
