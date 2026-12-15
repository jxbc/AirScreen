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

Enable **Settings → General → Recording overlay** for a translucent Start/Stop button at the right edge of the selected display. It stays mostly hidden and slides slightly out on hover and works while AirScreen is minimized. The overlay is excluded from screen recordings.
