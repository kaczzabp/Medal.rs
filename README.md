
# Rust Medal

### Something cool just happened? Press **F8**. It's saved.

A small, fast game clipper for Windows, written in Rust.
No feed, no ads, no home page. Just your clips.

[![Download](https://img.shields.io/badge/⬇_Download-for_Windows-b6f23c?style=for-the-badge&labelColor=111111)](https://github.com/kaczzabp/Medal.rs/releases/latest/download/RustMedal-Setup.exe)

![Windows 10 | 11](https://img.shields.io/badge/Windows-10_%7C_11-0078D6?style=flat-square&logo=windows)
![Made with Rust](https://img.shields.io/badge/made_with-Rust-b7410e?style=flat-square&logo=rust)
![Latest release](https://img.shields.io/github/v/release/kaczzabp/Medal.rs?style=flat-square&color=b6f23c)

</div>

---

## ✨ What you get

| | |
|---|---|
| 🎬 **Instant replay** | It always remembers the last moments. Press **F8** to keep them. |
| ✂️ **Built-in editor** | Cut out the boring parts, then save a copy or replace the original. |
| 🔗 **One-click links** | Upload a clip to Medal.tv and copy the link. Nothing uploads unless you ask. |
| 🎚️ **Your quality** | 360p to 1080p and beyond, up to 120 FPS. H.264, H.265 or AV1. |
| 🎙️ **Clean audio** | Game sound and mic with separate volumes, plus noise suppression. |
| 👻 **Out of the way** | Closes to the tray, can start with Windows, and updates itself. |

## 🪶 Light on your PC

Your graphics card does the heavy lifting. Recording **1080p at 60 FPS** used about
**a quarter of one CPU core** and **330 MB of memory** in testing on one PC.
Yours will differ.

## 🚀 Get started

1. **[Download the setup file](https://github.com/kaczzabp/Medal.rs/releases/latest/download/RustMedal-Setup.exe)** and run it. No administrator rights needed.
2. Choose where your clips go. Add a Medal token if you want to upload (you can skip it).
3. Play. When something happens, press **F8**. You'll hear a sound.

> [!NOTE]
> The app isn't code-signed yet, so Windows may show **"Windows protected your PC"**.
> Click **More info → Run anyway** if you downloaded it from this page.

## ✂️ Editing a clip

Click the **scissors** on any clip.

| Key | What it does |
|---|---|
| `←` `→` | Move through the clip |
| `S` | Split here |
| `Del` | Remove (or restore) the part under the marker |
| `Esc` | Close |

Split on both sides of the part you don't want, remove it, and save.
Cuts land about one second apart, and your video keeps its original quality.

## ⚙️ Settings

<div align="center">
<img src="assets/screenshot-quality.png" alt="Quality settings with Low, Standard, High and Custom presets" width="820">
</div>

- **Capture:** clip length (5–120 seconds), clip sound volume, start with Windows, updates
- **Quality:** presets or your own resolution, frame rate and bitrate
- **Audio:** which devices to record, volumes, microphone, noise suppression, mic test
- **Uploads:** Medal token, or a webhook (such as Discord)

## 🔑 Uploading to Medal

1. Sign in at [medal.tv](https://medal.tv).
2. Press `F12` → **Application** → **Cookies** → `https://medal.tv`.
3. Copy the value of **`medal-auth`**.
4. Paste it into **Settings → Uploads** and save.

Then click **Create Link** on a clip. Anyone with the link can watch it.

> [!WARNING]
> That token is as powerful as your password. **Never share it**, post it or send it
> to anyone. It stays on your PC and is only sent to Medal.

## ❓ Questions

<details>
<summary><b>Where are my clips and settings?</b></summary>

Clips are in the folder you picked at first start (by default `Videos\RustMedal`).
Settings and the log are in `%APPDATA%\RustMedal`. Uninstalling keeps both.
</details>

<details>
<summary><b>I closed the window. Is it still recording?</b></summary>

Yes. It lives in the system tray next to the clock (maybe behind the <b>^</b> arrow).
Right-click the icon and choose <b>Quit</b> to stop it.
</details>

<details>
<summary><b>Does it write to my disk all the time?</b></summary>

Yes, the replay buffer is kept in your temp folder as small files that are deleted
as you go. On the High preset that is at most about 5 GB per hour of writing,
which a modern SSD handles for years.
</details>

<details>
<summary><b>My H.265 or AV1 clip won't play somewhere.</b></summary>

Not every app or website supports them. Use <b>H.264</b> for clips you share.
AV1 also needs a recent graphics card.
</details>

<details>
<summary><b>How do I uninstall it?</b></summary>

Windows <b>Settings → Apps → Installed apps → Rust Medal → Uninstall</b>.
</details>

## 🛠️ Build it yourself

You need stable Rust (MSVC) and the Visual Studio C++ Build Tools.

```powershell
git clone https://github.com/kaczzabp/Medal.rs
cd Medal.rs
cargo test
cargo run --release
```

`tools\build-installer.ps1` builds the setup file into `dist\`.

---

<div align="center">
<sub>
Rust Medal is an independent fan project. It is <b>not affiliated with or endorsed by Medal.tv</b>.
Uploading uses Medal's unofficial API, so it can stop working at any time.
</sub>
</div>
