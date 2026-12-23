# Effects

Third-party files in this directory are unmodified copies of the official releases below. They are
not in the repository: [`scripts/update-effects.sh`](../scripts/update-effects.sh) downloads them and
contains the exact commits. Do not edit them. A new download also needs a line in `.gitignore`.

| Directory | Official release | License | Notices |
|---|---|---|---|
| `ACNet` | [TianZerL/ACNetGLSL](https://github.com/TianZerL/ACNetGLSL) | MIT | `LICENSE` |
| `Anime4K` | [bloc97/Anime4K](https://github.com/bloc97/Anime4K) | MIT | `LICENSE` |
| `CAS` | [AMD FidelityFX CAS](https://github.com/GPUOpen-Effects/FidelityFX-CAS) | MIT | `LICENSE.txt` |
| `CuNNy` | [funnyplanter/CuNNy](https://github.com/funnyplanter/CuNNy) | LGPL-3.0-or-later | `LICENSE`, file headers |
| `FSR` | [AMD FidelityFX FSR 1](https://github.com/GPUOpen-Effects/FidelityFX-FSR) | MIT | `license.txt` |
| `FSRCNNX` | [igv/FSRCNN-TensorFlow 1.1](https://github.com/igv/FSRCNN-TensorFlow/releases/tag/1.1) | LGPL-3.0-or-later (shaders), GPL-3.0 (repository) | file headers, `LICENSE` |
| `k7_modernAnime` | [hooke007/mpv_PlayKit](https://github.com/hooke007/mpv_PlayKit) | MIT | file header |
| `NIS` | [NVIDIA Image Scaling](https://github.com/NVIDIAGameWorks/NVIDIAImageScaling) | MIT | `licence.txt` |
| `NNEDI3`, `RAVU` | [bjin/mpv-prescalers](https://github.com/bjin/mpv-prescalers) | LGPL-3.0-or-later | `LICENSE`, file headers |
| `SGSR` | [Snapdragon GSR 1](https://github.com/SnapdragonStudios/snapdragon-gsr) | BSD-3-Clause | `LICENSE` |
| `SMAA` | [iryoku/smaa](https://github.com/iryoku/smaa) | MIT | `LICENSE.txt` |
| `SSimDownscaler` | [igv's gist](https://gist.github.com/igv/36508af3ffc84410fe39761d6969be10) | LGPL-3.0-or-later | file header |
| `libretro` | [libretro/slang-shaders](https://github.com/libretro/slang-shaders) | per file, see below | file headers |

Two files differ in form only: `SMAA/SMAA.hlsli` is upstream's `SMAA.hlsl` renamed, and
`NIS/coef_*.dds` hold the coefficient tables of upstream's `NIS_Config.h` as textures.

Licenses in `libretro`, as stated in the files:

| Shader | License |
|---|---|
| `crt-easymode` | GPL (no version stated) |
| `crt-hyllian-fast` | MIT |
| `crt-lottes`, `sharp-bilinear`, `image-adjustment` | public domain (`include/colorspace-tools.h`: GPL-2.0-or-later) |
| `gtu-v050` | GPL-3.0 |
| `bicubic`, `jinc2`, `lanczos6` | GPL-2.0-or-later |
| `mmpx` | MIT |
| `pixellate` | ISC |
| `xbrz` | MIT, with parts under GPL-3.0 |
| `adaptive-sharpen` | BSD-2-Clause |

## This project's own files

The `.hlsl` files and the presets in `xBRZ` and `MMPX` are part of this project
([0BSD](../LICENSE)). They run the libraries and shaders above, which keep their own licenses.
The NIS effects restate how NVIDIA's `NIS_Config.h` computes its constants, and the SMAA effects repeat
some macros of `SMAA.hlsl`. Both are MIT, and the files contain the notices.

## Adding effects

Put files into `~/.config/linux-visual-processor/effects`. Supported are

- mpv user shaders (`.glsl`, `.hook`) that hook `MAIN`, `RGB`, `LUMA` or `POSTKERNEL`,
- RetroArch presets (`.slangp`) without lookup textures, mipmaps, feedback or history,
- effects in [Magpie's format](https://github.com/Blinue/Magpie/wiki/MagpieFX) (`.hlsl`).
