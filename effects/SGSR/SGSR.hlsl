// SPDX-License-Identifier: 0BSD
// Runs Snapdragon Game Super Resolution 1 from Qualcomm's unmodified GLSL release,
// which is newer than their HLSL one and has fewer artifacts.
//!MAGPIE EFFECT
//!VERSION 4

//!TEXTURE
Texture2D INPUT;

//!SAMPLER
//!FILTER LINEAR
SamplerState sam;

//!PASS 1
//!DESC SGSR
//!STYLE PS
//!IN INPUT
//!OUT OUTPUT
// Express the GLSL of the release in HLSL.
#define vec2 float2
#define vec4 float4
#define highp
#define mediump
#define precision
#define layout(location)
#define in static
#define out static
#define uniform static
#define sampler2D int
#define textureLod(tex, p, lod) INPUT.SampleLevel(sam, p, lod)
#define textureGather(tex, p, channel) Gather(p, channel)
#define main Sgsr
float4 Gather(float2 p, int channel) {
	return channel == 0 ? INPUT.GatherRed(sam, p) : channel == 1 ? INPUT.GatherGreen(sam, p) : INPUT.GatherBlue(sam, p);
}
#include "sgsr1_shader_mobile.frag"
#undef in
#undef out
#undef uniform

float4 Pass1(float2 pos) {
	in_TEXCOORD0 = float4(pos, 0, 0);
	ViewportInfo[0] = float4(GetInputPt(), GetInputSize());
	Sgsr();
	return float4(out_Target0.rgb, 1);
}
