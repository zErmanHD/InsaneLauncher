# Insane (by InsaneTeam)

**Insane** is a high-performance **Windows & Linux** fork of [VODKA](https://github.com/skuza-oss/vodka) engineered for both **AMD (RDNA 2 / 3 / 4)** and **NVIDIA (RTX 20 / 30 / 40 / 50)** GPUs. It combines upstream VODKA `v0.9.0` with dedicated AMD & NVIDIA frame-time optimizations, FSR Multi-Frame Generation (2x/3x/4x), AMD FSR Ray Regeneration & Neural Rendering, Spotify in-game radio, an achievement system, and visual quality fixes — all in a unified, purple-themed desktop launcher with built-in auto-updates.

> [!IMPORTANT]
> **No copyrighted game files are included or distributed.** You must supply your own legal console/game files.

---

## Key Features & What They Do

### GPU & Frame-Time Optimizations (AMD + NVIDIA)
- **GPU Architecture Selector (`Auto / AMD / NVIDIA`)** — Automatically detects your GPU (or lets you override it in **Settings → Graphics**) to apply architecture-specific shader/pipeline optimizations alongside global improvements shared by both vendors.
- **AMD FSR Multi-Frame Generation (2x / 3x / 4x)** — Extends AMD FidelityFX Frame Generation to support 2x, 3x, and 4x frame pacing via an interruptible `VecDeque` pacer with smooth cadence delivery, fixing the 1.7–1.8x stall when Anti-Lag is turned off.
- **AMD Anti-Lag 2 Integration** — Pairs directly with FSR Frame Generation to cut input latency without breaking 3x/4x frame delivery.
- **NVIDIA Stutter & Freeze Elimination** — Keeps in-world graphics pipeline compilation on background workers (`LARP_WORLD_WAIT_MS=400` default) instead of stalling the main title thread, eliminating periodic 4–12s freezes on RTX cards.
- **Compiled with `x86-64-v3` + Fat-LTO** — Built with AVX2/FMA vectorization, `codegen-units = 1`, Fat-LTO, and `mimalloc` for maximum CPU throughput and 1% lows across all modern x86-64 CPUs.
- **2 MB Large Pages (`mimalloc`, Opt-In)** — Toggleable in **Settings → Advanced → Memory → 2 MB Large Pages** (`MIMALLOC_ALLOW_LARGE_OS_PAGES=1`). Recommended on systems with 16 GB+ RAM to reduce CPU dTLB misses; safely falls back to 4 KB pages if Windows lacks *Lock Pages in Memory*.

### Visual Quality, Ray Tracing & Denoising
- **AMD FSR Ray Regeneration (`rayregen`)** — Full AMD Ray Reconstruction / Regeneration integration with a 4-tap cross firefly pre-denoiser and mirror-aware roughness blending so glossy car paint stays razor-sharp instead of smearing.
- **AMD Neural Rendering (`vodka_nr.dll`)** — Integrated on both **Windows (D3D12)** and **Linux (Mesa RADV)** with live in-game sliders (Detail, Stabilize, Halo, Noise) and clean low-noise defaults.
- **Headlight Shadow Ripple Fix (`D16_S8` Depth-Bias Scaling)** — Scales integer `DepthBias` by `256×` when hosting `D16_S8` depth targets as `D24_UNORM_S8_UINT`, eliminating concentric shadow rings around car headlights at night on both AMD and NVIDIA. Enabled by default and toggleable in **Settings → Game → Fixes** (`LARP_D16_BIAS`).
- **Night & Shadow Noise Damping (RCAS / CAS)** — Luma-adaptive sharpening dampers and firefly protection in RCAS/CAS shaders reduce nighttime grain on vehicles and dark surfaces without softening daytime detail.
- **Enhanced Visual Fidelity** — Includes `texture_sharpness`, `full_reflections`, 16× anisotropic filtering by default, water Ray Reconstruction, and night glass flicker fixes.

### Gameplay, UI & Quality of Life
- **In-Game Achievements System** — Live achievement tracking with an in-game unlock toast notification and progress counter directly in the launcher (**Achievements** tab).
- **Spotify In-Game Radio** — Streams your active Spotify playback directly into the in-game vehicle radio on both **Linux** and **Windows** (`insane-spotify-radio.exe`).
- **In-Game Quit Button** — Cleanly exit the game directly from the in-game menu without killing processes.
- **Insane UI & Purple Theme** — Custom `VI INSANE` branding across the launcher, performance HUD, and F10 menu, with isolated config/data folders (`insane/`) so it never conflicts with stock VODKA installs.
- **Automatic Self-Updater** — Checks GitHub Releases (`zErmanHD/InsaneLauncher`), verifies SHA-256 checksums, and updates both `Insane.exe` and `Insane-Launcher.exe` in-place with automatic `.old` backup cleanup.

---

## Downloads & Installation

Grab the latest release from [**GitHub Releases**](https://github.com/zErmanHD/InsaneLauncher/releases/latest):

### Windows (`Insane-Windows-vX.Y.Z.zip`)
1. Extract the full archive into a clean folder (e.g., `C:\Games\Insane`).
2. Run **`Insane-Launcher.exe`**.
3. Point the launcher to your game folder (`game_scarlett_master.exe`), choose your GPU profile (`Auto`, `AMD`, or `NVIDIA`), and click **Play**.
4. Future updates can be installed directly from the launcher's built-in **Update** button (which downloads `insane-win64.zip`).

### Linux (`Insane-Linux-vX.Y.Z.tar.gz`)
1. Extract the archive into a clean folder (e.g., `~/insane`).
2. Run **`./insane-launcher`** (requires `umu-launcher` + GE-Proton 11-16+ or a configured Wine + `vkd3d-proton` prefix).
3. Mesa RADV is supported out of the box (including RDNA 4 FSR Ray Regeneration, MFG, and Neural Rendering).

---

## Building from Source

### Prerequisites
- Rust toolchain (`1.98.1` with target `x86_64-pc-windows-msvc` and `cargo-xwin` for cross-compiling from Linux)
- DirectX Shader Compiler (`dxc`)
- Node.js 20+ (for the Tauri launcher frontend)

### Build Commands (Linux host)
```bash
# 1. Build the Windows runtime (Insane.exe) + replacement DXIL shaders (x86-64-v3 + Fat-LTO)
DXC=/path/to/dxc bash linux/build.sh

# 2. Build the launcher frontend
cd launcher && ./node_modules/.bin/vite build

# 3. Build the native Linux launcher & Windows launcher
cd src-tauri
cargo +stable build --release
cargo +1.98.1 xwin build --release --target x86_64-pc-windows-msvc
```

---

## Credits & Upstream Attribution

**Insane** is maintained by **InsaneTeam** (`zErmanHD` & `Antigravity`) and builds upon the open-source work of the GTA VI PC community:

- **[VODKA (`skuza-oss/vodka`)](https://github.com/skuza-oss/vodka)** — Upstream runtime, D3D12 translation layer, shader compiler, and Tauri launcher foundation.
- **[PengVIn (Radicle)](https://radicle.network/nodes/oak.radicle.garden/rad%3Az2K8fticzSEZb5PF9YDFk2GHY3V3b)** — FSR Ray Regeneration on unfiltered reflections (ported code, GPL-3.0-or-later); inspiration and reference for AMD Multi-Frame Generation pacing, visual fidelity tuning, achievements, and Spotify in-game radio (original Linux-only project).
- **[aVIary (`CrumbleCode/aVIary`)](https://github.com/CrumbleCode/aVIary)** — The signed mod list behind Mods, Discover, and the model for its install rules (MIT).
- **[larp-more-better (`larp-more-better/larp-more-better`)](https://github.com/larp-more-better/larp-more-better)** — Reference for `D16_S8` depth-bias scaling (`LARP_D16_BIAS`) and `mimalloc` 2 MB Large Pages tuning.
- **[LarpCity (`larpcity/larp`)](https://github.com/larpcity/larp)** — Original Linux scripts, mod loader, and gameplay hooks integrated via upstream VODKA.

---

## License

Licensed under the **GNU General Public License v3.0 (GPL-3.0)**. See [LICENSE](LICENSE) for details.
