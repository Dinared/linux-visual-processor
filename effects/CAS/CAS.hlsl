// SPDX-License-Identifier: 0BSD
// Runs AMD FidelityFX Contrast Adaptive Sharpening from the unmodified ffx_cas.h.
//!MAGPIE EFFECT
//!VERSION 4

//!PARAMETER
//!LABEL Sharpness
//!DEFAULT 0.4
//!MIN 0
//!MAX 1
//!STEP 0.01
float sharpness;

//!TEXTURE
Texture2D INPUT;

//!TEXTURE
//!WIDTH INPUT_WIDTH
//!HEIGHT INPUT_HEIGHT
Texture2D OUTPUT;

//!PASS 1
//!DESC CAS
//!IN INPUT
//!OUT OUTPUT
//!BLOCK_SIZE 8
//!NUM_THREADS 8, 8
#define A_GPU 1
#define A_HLSL 1
#include "ffx_a.h"
AF3 CasLoad(ASU2 p) { return INPUT.Load(int3(clamp(p, 0, int2(GetInputSize()) - 1), 0)).rgb; }
// The filter works on linear light; gamma 2 is close enough and cheap.
void CasInput(inout AF1 r, inout AF1 g, inout AF1 b) { r *= r; g *= g; b *= b; }
#include "ffx_cas.h"

void Pass1(uint2 blockStart, uint3 threadId) {
	uint2 pos = blockStart + threadId.xy;
	float2 inSize = GetInputSize(), outSize = GetOutputSize();
	uint4 const0, const1;
	CasSetup(const0, const1, sharpness, inSize.x, inSize.y, outSize.x, outSize.y);
	float3 c;
	CasFilter(c.r, c.g, c.b, pos, const0, const1, true);
	OUTPUT[pos] = float4(sqrt(saturate(c)), 1);
}
