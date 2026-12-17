# Air Screen Recorder
<img width="770" height="176" alt="image" src="https://github.com/user-attachments/assets/3cbbefdd-7398-45d6-8a9a-f503f10c6d90" />

A fast, lightweight, and powerful way to capture video from your screen.

I asked myself: why should I use the built-in Windows screen recorder when it only records at 30 FPS and lacks flexible settings? Why should I use NVIDIA's recording tools when they consume significantly more system resources while running in the background?
And that's how ASR was born — written in Rust :)

## Why AirScreen?

Here's what makes AirScreen stand out:

- **Frame Interpolation** — Optional post-processing techniques make your recordings smoother.
- **Frame Generation (GTX 1650 or better)** — Unlock the full potential of your graphics card to achieve smoother video output, with up to 3x better results than traditional frame interpolation. *(Currently in beta testing.)*
- **CPU or GPU Capture** — Depending on your hardware workload, one capture method may be more efficient than the other. Test both to find what works best for your setup.
- **Unified Hotkeys** — No need to assign separate key combinations to start and stop recording. (Looking at you, OBS. If you know, you know.)
- **Flexible Screen Capture** — Record your entire screen, a specific window, or a selected region. Capture presets are also available.
- **Recording Timer** — Set a delay before your recording starts.
- **Multiple Encoders** — NVENC, Quick Sync, AMF, and x264.
- **Popular Video Formats** — MP4, MKV, WebM, and AVI.
- **Extended FPS Range** — Record your screen at anywhere from 15 to 240 FPS.
- **Flexible Audio Management** — Record multiple independent audio tracks to mix them in your favorite video editor, or adjust the volume of each application individually.
- **Three Compression Presets** — Keep it simple. Choose what matters most to you: smaller file sizes or exceptional video quality.

**Built with Rust. Designed for performance. Free forever.**

## NVIDIA FG for video files

Open **Settings → NVIDIA FG** to choose any video file supported by FFmpeg, including videos recorded outside AirScreen. Select **MP4, WebM, AVI, or MKV**, choose **High, Balanced, or Compact** quality, then click **Process**. NVIDIA FG doubles the frame rate and saves a separate file in the selected save folder. The source stays unchanged. Processing requires a compatible NVIDIA GPU and the Frame Generation runtime in `tools/fruc`.

## Recording overlay

Enable **Settings → General → Recording overlay** for a translucent Start/Stop button at the right edge of the selected display. Choose **Compact** for the original size, **Invisible** for a taller, more transparent overlay shifted further right, or **Convenient** for a control spanning 70% of the screen height with only a 2-pixel edge visible until hovered. Convenient stays translucent on hover. The overlay works while AirScreen is minimized and is excluded from screen recordings.

## GPU Frame Generation pipeline

NVIDIA FG uses NVEncC 9.43 for **NVDEC → CUDA/VRAM → NVIDIA FRUC → NVENC**. Intermediate video frames stay in GPU memory. Output validation also uses GPU decoding. FFmpeg adds audio after video processing, avoiding NVEncC audio preread failures. MP4, MKV and AVI reuse the encoded video without re-encoding. WebM uses a temporary lossless HEVC bitstream and an additional GPU AV1 export pass for decoder compatibility. Temporary video files are removed on completion or cancellation.

Run `setup-encoder.ps1` to install the pinned GPU runtime in `tools/nvenc` with SHA-256 verification. Keep this folder with AirScreen when moving the app. The runtime uses approximately 283 MiB; no CUDA Toolkit installation is needed.

NVDEC support depends on the input codec and GPU. When hardware decoding is unavailable, NVEncC can decode on the CPU while keeping FRUC and video encoding on the GPU. Unsupported dimensions, rotation, output encoders, or a missing runtime use the existing compatibility path. The encoder status identifies the active path. Frame Generation preserves the original frames and adds one intermediate frame between each pair; the GPU pipeline does not append an artificial final duplicate.

Enable **Settings → General → Live logs** to add the **Errors** tab to Settings. It shows processing errors, including the full reasons for switching to compatibility mode. The log stays available after processing, supports copying, and can be cleared with **Clear**.

Runtime source and options: [NVEnc 9.43](https://github.com/rigaya/NVEnc/releases/tag/9.43), [NVEncC options](https://github.com/rigaya/NVEnc/blob/9.43/NVEncC_Options.en.md). NVIDIA's [Optical Flow SDK license](https://docs.nvidia.com/video-technologies/optical-flow-sdk/license/index.html) and [CUDA license](https://docs.nvidia.com/cuda/eula/index.html) apply to their components.
