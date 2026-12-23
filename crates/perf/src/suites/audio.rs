//! Audio loopback, resampling, ring buffer and gain stage benchmarks.

use std::hint::black_box;

use openterface_kvm_essential_audio::{
    match_audio_input, resample_linear, AudioDeviceDescriptor, AudioFormat, AudioRingBuffer,
    GainStage, LoopbackProcessor, SampleFormat,
};

use crate::harness::Case;

/// One 10 ms stereo chunk at 48 kHz (480 frames, 960 interleaved samples).
const STEREO_CHUNK_SAMPLES: usize = 960;
/// One 10 ms mono chunk at 48 kHz (480 frames).
const MONO_CHUNK_SAMPLES: usize = 480;
/// A one-second stereo stream at 48 kHz.
const ONE_SECOND_STEREO_SAMPLES: usize = 96_000;

fn signal(len: usize) -> Vec<i16> {
    (0..len)
        .map(|index| ((index as i32 * 37) % 2000 - 1000) as i16)
        .collect()
}

fn stereo_48k() -> AudioFormat {
    AudioFormat::new(48_000, 2, SampleFormat::I16)
}

pub fn register(cases: &mut Vec<Case>) {
    register_loopback_cases(cases);
    register_format_cases(cases);
    register_component_cases(cases);
    register_matching_cases(cases);
}

fn register_loopback_cases(cases: &mut Vec<Case>) {
    let input = stereo_48k();
    let output = stereo_48k();
    let mut processor =
        LoopbackProcessor::new(input, output, 60, 480, 0.8, false, 480).expect("processor");
    let chunk = signal(STEREO_CHUNK_SAMPLES);
    cases.push(
        Case::new("audio", "loopback/48k_stereo_pass_through", move || {
            for _ in 0..100 {
                processor.push(&chunk);
                let output = processor.process_chunk();
                black_box(output.len());
            }
        })
        .workload("100 x 10 ms stereo chunks, 48 kHz -> 48 kHz")
        .unit("chunk")
        .ops_per_run(100)
        .budget_ms(1.0)
        .alloc_budget(0)
        .note(
            "a 10 ms chunk must process far below its 10 ms realtime budget, without heap traffic",
        ),
    );

    let input = stereo_48k();
    let output = AudioFormat::new(44_100, 2, SampleFormat::I16);
    let mut processor =
        LoopbackProcessor::new(input, output, 60, 480, 0.8, false, 480).expect("processor");
    let chunk = signal(STEREO_CHUNK_SAMPLES);
    cases.push(
        Case::new("audio", "loopback/48k_to_44_1k_stereo", move || {
            for _ in 0..100 {
                processor.push(&chunk);
                let output = processor.process_chunk();
                black_box(output.len());
            }
        })
        .workload("100 x 10 ms stereo chunks, 48 kHz -> 44.1 kHz")
        .unit("chunk")
        .ops_per_run(100)
        .budget_ms(1.0)
        .note("resampling path; resample_linear allocates a fresh output Vec for every chunk"),
    );

    let input = AudioFormat::new(48_000, 1, SampleFormat::I16);
    let output = AudioFormat::new(44_100, 2, SampleFormat::I16);
    let mut processor =
        LoopbackProcessor::new(input, output, 60, 480, 0.8, false, 480).expect("processor");
    let chunk = signal(MONO_CHUNK_SAMPLES);
    cases.push(
        Case::new("audio", "loopback/48k_mono_to_44_1k_stereo", move || {
            for _ in 0..100 {
                processor.push(&chunk);
                let output = processor.process_chunk();
                black_box(output.len());
            }
        })
        .workload("100 x 10 ms mono chunks, 48 kHz mono -> 44.1 kHz stereo")
        .unit("chunk")
        .ops_per_run(100)
        .budget_ms(1.0)
        .note("channel conversion + resampling path"),
    );
}

fn register_format_cases(cases: &mut Vec<Case>) {
    let samples = signal(ONE_SECOND_STEREO_SAMPLES);
    cases.push(
        Case::new("audio", "format/resample_1s_48k_to_44_1k", move || {
            let out = resample_linear(&samples, 48_000, 44_100, 2);
            black_box(out.len());
        })
        .workload("1 s stereo audio, 48 kHz -> 44.1 kHz")
        .unit("job")
        .budget_ms(10.0)
        .note("budget is 1% of the 1 s realtime duration; placeholder linear resampler (f64 per sample)"),
    );

    let samples = signal(ONE_SECOND_STEREO_SAMPLES);
    cases.push(
        Case::new("audio", "format/convert_channels_2to1", move || {
            let out = openterface_kvm_essential_audio::convert_channels(&samples, 2, 1);
            black_box(out.len());
        })
        .workload("1 s stereo -> mono")
        .unit("job")
        .budget_ms(10.0)
        .note("budget is 1% of the 1 s realtime duration"),
    );
}

fn register_component_cases(cases: &mut Vec<Case>) {
    let mut ring = AudioRingBuffer::new(5_760);
    let chunk = signal(STEREO_CHUNK_SAMPLES);
    let mut out = vec![0i16; STEREO_CHUNK_SAMPLES];
    cases.push(
        Case::new("audio", "ring/push_pop_10ms_chunk", move || {
            for _ in 0..1_000 {
                ring.push(&chunk);
                black_box(ring.pop_into(&mut out));
            }
        })
        .workload("1000 x 10 ms stereo chunks pushed and popped")
        .unit("chunk")
        .ops_per_run(1_000)
        .budget_us(100.0)
        .alloc_budget(0)
        .note("bounded ring buffer runs on the capture and playback threads"),
    );

    let mut gain = GainStage::new(2);
    let mut buffer = vec![1000i16; STEREO_CHUNK_SAMPLES];
    cases.push(
        Case::new("audio", "gain/process_10ms_chunk", move || {
            for _ in 0..1_000 {
                gain.process(&mut buffer);
                black_box(buffer[0]);
            }
        })
        .workload("1000 x 10 ms stereo chunks through the gain stage")
        .unit("chunk")
        .ops_per_run(1_000)
        .budget_us(100.0)
        .alloc_budget(0)
        .note("per-frame linear gain ramp with round/clamp per sample"),
    );
}

fn register_matching_cases(cases: &mut Vec<Case>) {
    let mut devices = Vec::new();
    for index in 0..64 {
        devices.push(AudioDeviceDescriptor {
            uid: format!("device-{index}"),
            name: format!("Built-in Audio {index}"),
            model_uid: format!("Model {index}"),
            manufacturer: "Test".to_string(),
            transport: "usb".to_string(),
            input_channels: u16::from(index % 3 == 0),
            output_channels: 2,
            sample_rate: 48_000,
            is_default_input: false,
            is_default_output: index == 0,
            vendor_id: None,
            product_id: None,
        });
    }
    cases.push(
        Case::new("audio", "matching/scan_64_devices", move || {
            let selection = match_audio_input(&devices, None);
            black_box(selection.is_err());
        })
        .workload("scan 64 host audio devices for an Openterface input")
        .unit("call")
        .budget_us(100.0)
        .note("runs on device hot-plug / startup; informational"),
    );
}
