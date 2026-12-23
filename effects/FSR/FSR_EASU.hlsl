// SPDX-License-Identifier: 0BSD
// Runs the upscaling pass of AMD FidelityFX Super Resolution 1 from the unmodified ffx_fsr1.h.
//!MAGPIE EFFECT
//!VERSION 4

//!TEXTURE
Texture2D INPUT;

//!SAMPLER
//!FILTER LINEAR
SamplerState sam;

//!PASS 1
//!DESC EASU
//!IN INPUT
//!OUT OUTPUT
//!BLOCK_SIZE 8
//!NUM_THREADS 8, 8
#define A_GPU 1
#define A_HLSL 1
#include "ffx_a.h"
#define FSR_EASU_F 1
AF4 FsrEasuRF(AF2 p) { return INPUT.GatherRed(sam, p); }
AF4 FsrEasuGF(AF2 p) { return INPUT.GatherGreen(sam, p); }
AF4 FsrEasuBF(AF2 p) { return INPUT.GatherBlue(sam, p); }
#include "ffx_fsr1.h"

void Pass1(uint2 blockStart, uint3 threadId) {
	uint2 pos = blockStart + threadId.xy;
	float2 inSize = GetInputSize(), outSize = GetOutputSize();
	uint4 con0, con1, con2, con3;
	FsrEasuCon(con0, con1, con2, con3, inSize.x, inSize.y, inSize.x, inSize.y, outSize.x, outSize.y);
	float3 c;
	FsrEasuF(c, pos, con0, con1, con2, con3);
	OUTPUT[pos] = float4(c, 1);
}
