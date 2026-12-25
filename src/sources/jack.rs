pub fn pipeline_description() -> &'static str {
    "jackaudiosrc client-name=VideoRecorder connect=auto do-timestamp=true ! audioconvert ! audioresample ! audio/x-raw,format=F32LE,channels=1,rate=48000 ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=4 ! appsink name=audio_sink max-buffers=4 drop=true sync=true"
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
