// SPDX-License-Identifier: 0BSD
// Runs the sharpening pass of AMD FidelityFX Super Resolution 1 from the unmodified ffx_fsr1.h.
//!MAGPIE EFFECT
//!VERSION 4

//!PARAMETER
//!LABEL Sharpness
//!DEFAULT 0.9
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
//!DESC RCAS
//!IN INPUT
//!OUT OUTPUT
//!BLOCK_SIZE 8
//!NUM_THREADS 8, 8
#define A_GPU 1
#define A_HLSL 1
#include "ffx_a.h"
#define FSR_RCAS_F 1
AF4 FsrRcasLoadF(ASU2 p) { return INPUT.Load(int3(clamp(p, 0, int2(GetInputSize()) - 1), 0)); }
void FsrRcasInputF(inout AF1 r, inout AF1 g, inout AF1 b) {}
#include "ffx_fsr1.h"

void Pass1(uint2 blockStart, uint3 threadId) {
	uint2 pos = blockStart + threadId.xy;
	uint4 con;
	// The library measures in stops of reduction: 0 is the sharpest, 2 is hardly visible.
	FsrRcasCon(con, 2.0 * (1.0 - sharpness));
	float3 c;
	FsrRcasF(c.r, c.g, c.b, pos, con);
	OUTPUT[pos] = float4(c, 1);
}
