#!/bin/bash
# Replaces the third-party files in effects/ by the official releases, unmodified, from the commits
# pinned below. This project's own files (effects/**/*.hlsl, the .slangp presets in effects/xBRZ and
# effects/MMPX) are left alone. Usage: scripts/update-effects.sh [directory for the downloads]
set -euo pipefail
cd "$(dirname "$0")/../effects"
cache=${1:-$(mktemp -d)}
mkdir -p "$cache"

fetch() { # <directory> <git url> <commit>
    [ -d "$cache/$1" ] || git clone -q --filter=blob:none --no-checkout "$2" "$cache/$1"
    git -C "$cache/$1" checkout -q "$3"
}
gh=https://github.com
fetch anime4k     $gh/bloc97/Anime4K                       7684e9586f8dcc738af08a1cdceb024cc184f426 &
fetch acnet       $gh/TianZerL/ACNetGLSL                   c7d2d8dbb5364c550e5bfb738860fc9bcc0ea424 &
fetch cunny       $gh/funnyplanter/CuNNy                   906031bb00c15dd6a6bbbaa21c0eb0b724ca8437 &
fetch prescalers  $gh/bjin/mpv-prescalers                  b3f0a59d68f33b7162051ea5970a5169558f0ea2 &
fetch k7          $gh/hooke007/mpv_PlayKit                 0b844fb9f17e51a7efb7644dae166e7dc558e768 &
fetch slang       $gh/libretro/slang-shaders               3f4b8a3570d77de3f954effe053f62e855350885 &
fetch fsr         $gh/GPUOpen-Effects/FidelityFX-FSR       a21ffb8f6c13233ba336352bdff293894c706575 &
fetch cas         $gh/GPUOpen-Effects/FidelityFX-CAS       9fabcc9a2c45f958aff55ddfda337e74ef894b7f &
fetch nis         $gh/NVIDIAGameWorks/NVIDIAImageScaling   35e13ba316c98eeecf16f37eae70ce88019911f6 &
fetch smaa        $gh/iryoku/smaa                          71c806a838bdd7d517df19192a20f0c61b3ca29d &
fetch sgsr        $gh/SnapdragonStudios/snapdragon-gsr     d926f074bcb9d714e179f1ce0fcb9ee2eeb5074e &
fetch fsrcnnx     $gh/igv/FSRCNN-TensorFlow                ea173caa522924e75b5ad0ae5c89d0595ec5d495 &
fetch ssim        https://gist.github.com/36508af3ffc84410fe39761d6969be10 38992bce7f9ff844f800820df0908692b65bb74a &
for job in $(jobs -p); do wait "$job"; done
for name in FSRCNNX_x2_8-0-4-1 FSRCNNX_x2_16-0-4-1; do
    [ -f "$cache/$name.glsl" ] ||
        curl -sSfL -o "$cache/$name.glsl" "$gh/igv/FSRCNN-TensorFlow/releases/download/1.1/$name.glsl"
done

put() { # <target directory> <files...>
    local dir=$1; shift
    mkdir -p "$dir"
    install -m644 -t "$dir" "$@"
}
s=$cache

# mpv shaders. The left out Anime4K helpers only make sense inside mpv's own scaling.
find "$s"/anime4k/glsl/{Restore,Upscale,Upscale+Denoise,Denoise,Deblur,Experimental-Effects} -name '*.glsl' \
    ! -name '*AutoDownscale*' ! -name '*Clamp_Highlights*' -print0 | xargs -0 install -m644 -Dt Anime4K
put Anime4K "$s"/anime4k/LICENSE
put ACNet "$s"/acnet/glsl/{acnet,acnet-legacy,arnet}/*.glsl "$s"/acnet/LICENSE
put CuNNy "$s"/cunny/mpv/{ds,soft}/*.glsl "$s"/cunny/LICENSE
put FSRCNNX "$s"/FSRCNNX_*.glsl "$s"/fsrcnnx/LICENSE
put RAVU "$s"/prescalers/ravu-{lite,lite-ar}-r?.hook "$s"/prescalers/ravu-{r?,zoom-r?,zoom-ar-r?}-rgb.hook \
    "$s"/prescalers/compute/ravu-3x-r?-rgb.hook "$s"/prescalers/LICENSE
put NNEDI3 "$s"/prescalers/nnedi3-*.hook "$s"/prescalers/LICENSE
put k7_modernAnime "$s"/k7/portable_config/shaders/ESRGAN/k7_modernAnime_FHD_x2.glsl
put SSimDownscaler "$s"/ssim/SSimDownscaler.glsl

# Libraries used by this project's wrappers.
put FSR "$s"/fsr/ffx-fsr/{ffx_a.h,ffx_fsr1.h} "$s"/fsr/license.txt
put CAS "$s"/cas/ffx-cas/{ffx_a.h,ffx_cas.h} "$s"/cas/LICENSE.txt
put NIS "$s"/nis/NIS/NIS_Scaler.h "$s"/nis/licence.txt
put SMAA "$s"/smaa/SMAA.hlsl "$s"/smaa/Textures/{AreaTexDX10,SearchTex}.dds "$s"/smaa/LICENSE.txt
mv SMAA/SMAA.hlsl SMAA/SMAA.hlsli # Not an effect by itself; the contents are unchanged.
put SGSR "$s"/sgsr/sgsr/v1/include/glsl/sgsr1_shader_mobile.frag "$s"/sgsr/LICENSE

# NIS has its filter coefficients in a C++ header. Convert them to textures, losslessly.
python3 -I - "$s/nis/NIS/NIS_Config.h" NIS <<'PY'
import re, struct, sys
text = open(sys.argv[1]).read()
for name in "coef_scale", "coef_usm":
    body = re.search(r"float " + name + r"\[kPhaseCount\]\[kFilterSize\] = \{(.*?)\n    \};", text, re.S)[1]
    values = [float(v) for v in re.findall(r"(-?[\d.]+)f", body)]
    assert len(values) == 64 * 8, (name, len(values))
    # Uncompressed DDS, 2x64 texels of R32G32B32A32_FLOAT.
    header = [124, 0x1007, 64, 2, 0, 0, 0] + [0] * 11 + [32, 4, 116, 0, 0, 0, 0, 0] + [0x1000, 0, 0, 0, 0]
    with open(f"{sys.argv[2]}/{name}.dds", "wb") as f:
        f.write(b"DDS " + struct.pack("<31I", *header) + struct.pack("<512f", *values))
PY

# RetroArch presets with all files they refer to, in their original layout.
libretro() { # <paths relative to the repository...>
    for f in "$@"; do install -m644 -D "$s/slang/$f" "libretro/$f"; done
}
libretro crt/crt-{easymode,lottes}.slangp crt/shaders/crt-{easymode,lottes}.slang \
    crt/crt-hyllian-fast.slangp crt/shaders/hyllian/crt-hyllian-fast.slang \
    crt/gtu-v050.slangp crt/shaders/gtu-v050/{config.h,pass1.slang,pass2.slang,pass3.slang} \
    interpolation/{bicubic,jinc2,lanczos6}.slangp interpolation/shaders/{bicubic,jinc2}.slang \
    interpolation/shaders/lanczos/lanczos6-{x,y}.slang \
    pixel-art-scaling/{pixellate,sharp-bilinear}.slangp pixel-art-scaling/shaders/{pixellate,sharp-bilinear}.slang \
    edge-smoothing/xbrz/xbrz-freescale.slangp edge-smoothing/xbrz/shaders/{2xbrz,4xbrz,5xbrz,6xbrz,xbrz-freescale}.slang \
    edge-smoothing/scalenx/shaders/mmpx.slang \
    sharpen/adaptive-sharpen.slangp sharpen/shaders/adaptive-sharpen.slang \
    misc/image-adjustment.slangp misc/shaders/image-adjustment.slang include/colorspace-tools.h
