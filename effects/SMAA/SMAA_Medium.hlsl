// SPDX-License-Identifier: 0BSD AND MIT
// Runs SMAA 1x (Medium preset) from the unmodified SMAA.hlsl of the reference implementation.
//
// Some of the macros are those of SMAA.hlsl, which has this license:
//
// Copyright (C) 2013 Jorge Jimenez (jorge@iryoku.com)
// Copyright (C) 2013 Jose I. Echevarria (joseignacioechevarria@gmail.com)
// Copyright (C) 2013 Belen Masia (bmasia@unizar.es)
// Copyright (C) 2013 Fernando Navarro (fernandn@microsoft.com)
// Copyright (C) 2013 Diego Gutierrez (diegog@unizar.es)
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software. As clarification, there is no
// requirement that the copyright notice and permission be included in binary
// distributions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//!MAGPIE EFFECT
//!VERSION 4

//!TEXTURE
Texture2D INPUT;

//!TEXTURE
//!WIDTH INPUT_WIDTH
//!HEIGHT INPUT_HEIGHT
Texture2D OUTPUT;

//!TEXTURE
//!WIDTH INPUT_WIDTH
//!HEIGHT INPUT_HEIGHT
//!FORMAT R8G8_UNORM
Texture2D edgesTex;

//!TEXTURE
//!WIDTH INPUT_WIDTH
//!HEIGHT INPUT_HEIGHT
//!FORMAT R8G8B8A8_UNORM
Texture2D blendTex;

//!TEXTURE
//!SOURCE AreaTexDX10.dds
Texture2D areaTex;

//!TEXTURE
//!SOURCE SearchTex.dds
//!FORMAT R8_UNORM
Texture2D searchTex;

//!SAMPLER
//!FILTER LINEAR
SamplerState LinearSampler;

//!SAMPLER
//!FILTER POINT
SamplerState PointSampler;

//!COMMON
#define SMAA_RT_METRICS float4(GetInputPt(), GetInputSize())
#define SMAA_PRESET_MEDIUM
#define SMAA_CUSTOM_SL
// The search texture has a single channel, all others are read as they are.
#define SMAATexture2D(tex) SMAA_TEXTURE_##tex tex
#define SMAA_TEXTURE_colorTex Texture2D<float4>
#define SMAA_TEXTURE_edgesTex Texture2D<float2>
#define SMAA_TEXTURE_areaTex Texture2D<float4>
#define SMAA_TEXTURE_searchTex Texture2D<float>
#define SMAA_TEXTURE_blendTex Texture2D<float4>
#define SMAA_TEXTURE_predicationTex Texture2D<float4>
#define SMAA_TEXTURE_velocityTex Texture2D<float2>
#define SMAA_TEXTURE_depthTex Texture2D<float4>
#define SMAA_TEXTURE_currentColorTex Texture2D<float4>
#define SMAA_TEXTURE_previousColorTex Texture2D<float4>
#define SMAA_TEXTURE_tex Texture2D<float4>
#define SMAATexturePass2D(tex) tex
#define SMAASampleLevelZero(tex, coord) tex.SampleLevel(LinearSampler, coord, 0)
#define SMAASampleLevelZeroPoint(tex, coord) tex.SampleLevel(PointSampler, coord, 0)
#define SMAASampleLevelZeroOffset(tex, coord, offset) tex.SampleLevel(LinearSampler, coord, 0, offset)
#define SMAASample SMAASampleLevelZero
#define SMAASamplePoint SMAASampleLevelZeroPoint
#define SMAASampleOffset SMAASampleLevelZeroOffset
#define SMAA_SEARCHTEX_SELECT(sample) sample
#define SMAA_FLATTEN [flatten]
#define SMAA_BRANCH [branch]
// Compute shaders cannot discard pixels, but no edge is the same as an empty one.
#define discard return float2(0, 0)
#include "SMAA.hlsli"
#undef discard

//!PASS 1
//!DESC Edge detection
//!STYLE PS
//!IN INPUT
//!OUT edgesTex
float2 Pass1(float2 pos) {
	float4 offset[3];
	SMAAEdgeDetectionVS(pos, offset);
	return SMAALumaEdgeDetectionPS(pos, offset, INPUT);
}

//!PASS 2
//!DESC Blending weights
//!STYLE PS
//!IN edgesTex, areaTex, searchTex
//!OUT blendTex
float4 Pass2(float2 pos) {
	float2 pixcoord;
	float4 offset[3];
	SMAABlendingWeightCalculationVS(pos, pixcoord, offset);
	return SMAABlendingWeightCalculationPS(pos, pixcoord, offset, edgesTex, areaTex, searchTex, 0);
}

//!PASS 3
//!DESC Blending
//!STYLE PS
//!IN INPUT, blendTex
//!OUT OUTPUT
float4 Pass3(float2 pos) {
	float4 offset;
	SMAANeighborhoodBlendingVS(pos, offset);
	return SMAANeighborhoodBlendingPS(pos, offset, INPUT, blendTex);
}
