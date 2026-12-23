// SPDX-License-Identifier: 0BSD
// Keeps pixels crisp and blends only where an output pixel covers two of them.
//!MAGPIE EFFECT
//!VERSION 4

//!TEXTURE
Texture2D INPUT;

//!SAMPLER
//!FILTER LINEAR
SamplerState sam;

//!PASS 1
//!STYLE PS
//!IN INPUT
//!OUT OUTPUT
float4 Pass1(float2 pos) {
	float2 texel = pos * GetInputSize();
	float2 edge = round(texel);
	// Shrink the blend between two pixels to the width of one output pixel.
	float2 blend = clamp((texel - edge) * max(GetScale(), 1), -0.5, 0.5);
	return INPUT.SampleLevel(sam, (edge + blend) * GetInputPt(), 0);
}
