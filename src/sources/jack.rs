pub fn pipeline_description(input: u8, channels: u32) -> String {
    let input = input.clamp(1, 3);
    let channels = if channels == 1 { 1 } else { 2 };
    format!(
        "jackaudiosrc client-name=VideoRecorder-{input} connect=none do-timestamp=true ! audioconvert ! audio/x-raw,format=F32LE,channels={channels} ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=4 ! appsink name=audio_sink max-buffers=4 drop=true sync=true"
    )
}

pub fn rms_level(bytes: &[u8]) -> f64 {
    let mut sum = 0.0;
    let mut count = 0usize;
    for chunk in bytes.chunks_exact(4) {
        let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64;
        sum += value * value;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::pipeline_description;

    #[test]
    fn pipeline_uses_configured_channels_and_preserves_server_rate() {
        let mono = pipeline_description(1, 1);
        let stereo = pipeline_description(2, 2);
        assert!(mono.contains("client-name=VideoRecorder-1"));
        assert!(mono.contains("channels=1"));
        assert!(stereo.contains("client-name=VideoRecorder-2"));
        assert!(stereo.contains("channels=2"));
        assert!(!stereo.contains("rate="));
        assert!(!stereo.contains("audioresample"));
        assert!(stereo.contains("connect=none"));
    }
}
