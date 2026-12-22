//! In-process loopback tests for the audio pipeline (plan §3.6 / §4.2 P4).

use std::time::Duration;

use openterface_kvm_essential_audio::{
    convert_channels, resample_linear, AudioError, AudioFormat, AudioRingBuffer, AudioSink,
    AudioSource, FakeAudioSink, FakeAudioSource, GainStage, SampleFormat,
};

fn stereo_48k() -> AudioFormat {
    AudioFormat::new(48_000, 2, SampleFormat::I16)
}

#[test]
fn sine_loops_through_ring_gain_to_sink() {
    let format = stereo_48k();
    let mut source = FakeAudioSource::new(format, 480.0);
    let mut sink = FakeAudioSink::new(format);
    source.open();
    sink.open();

    let mut ring = AudioRingBuffer::for_format(format);
    assert_eq!(ring.capacity(), 5760);
    let mut gain = GainStage::with_fade(format.channels, 4);

    // 3 chunks of 8 stereo frames (16 samples) each.
    let mut chunk = [0i16; 16];
    for _ in 0..3 {
        let read = source.read(&mut chunk, Duration::from_millis(10)).unwrap();
        assert_eq!(read, chunk.len());
        ring.push(&chunk[..read]);

        let mut out = [0i16; 16];
        let real = ring.pop_into(&mut out);
        assert_eq!(real, 16);
        gain.process(&mut out);
        sink.write(&out).unwrap();
    }

    assert_eq!(source.emitted_frames(), 24);
    assert_eq!(sink.written_frames(), 24);
    assert_eq!(ring.stats().underrun_count, 0);
    assert!(ring.is_empty());

    // Fade-in starts at silence: frame 0 (2 samples) is zeroed.
    assert_eq!(&sink.written()[0..2], &[0, 0]);
    // After the 4-frame fade the sine is at full amplitude.
    assert!(sink.written()[24..].iter().any(|&sample| sample != 0));
    // Stereo channels are identical for the mono sine generator.
    assert!(sink
        .written()
        .chunks_exact(2)
        .all(|frame| frame[0] == frame[1]));
    assert!(gain.is_settled());
    assert_eq!(gain.current_gain(), 1.0);
}

#[test]
fn underrun_outputs_silence_and_mute_zeroes_output() {
    let mut ring = AudioRingBuffer::new(4);
    ring.push(&[100, 200]);

    let mut out = [9i16; 4];
    assert_eq!(ring.pop_into(&mut out), 2);
    assert_eq!(out, [100, 200, 0, 0]);
    assert_eq!(ring.stats().underrun_count, 1);
    assert_eq!(ring.stats().underrun_samples, 2);

    // With zero fade the gain snaps to target immediately -> passthrough.
    let mut gain = GainStage::with_fade(1, 0);
    gain.process(&mut out);
    assert_eq!(out, [100, 200, 0, 0]);

    gain.set_muted(true);
    gain.process(&mut out);
    assert_eq!(out, [0, 0, 0, 0]);
}

#[test]
fn source_disconnect_and_unplug_are_recoverable() {
    let format = stereo_48k();
    let mut source = FakeAudioSource::new(format, 440.0);
    let mut buf = [0i16; 8];
    assert_eq!(
        source.read(&mut buf, Duration::ZERO),
        Err(AudioError::NotStarted)
    );

    source.open();
    source.disconnect_for(1);
    assert_eq!(
        source.read(&mut buf, Duration::ZERO),
        Err(AudioError::Disconnected)
    );
    // Transient outage clears on the next read.
    assert_eq!(source.read(&mut buf, Duration::ZERO), Ok(8));

    // Device removal requires an explicit reopen (hot-plug reconnect).
    source.unplug();
    assert_eq!(
        source.read(&mut buf, Duration::ZERO),
        Err(AudioError::NotStarted)
    );
    source.open();
    assert_eq!(source.read(&mut buf, Duration::ZERO), Ok(8));
}

#[test]
fn resample_downmix_golden_lengths() {
    // 480 stereo frames at 48 kHz: left = n, right = -n.
    let input: Vec<i16> = (0..480)
        .flat_map(|frame| {
            let value = (frame as i16) * 10;
            [value, -value]
        })
        .collect();

    let resampled = resample_linear(&input, 48_000, 44_100, 2);
    assert_eq!(resampled.len() % 2, 0);
    assert_eq!(resampled.len() / 2, 441);

    let mono = convert_channels(&resampled, 2, 1);
    assert_eq!(mono.len(), 441);
    // Opposing channels average to silence.
    assert!(mono.iter().all(|&sample| sample == 0));
}
