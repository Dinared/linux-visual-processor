// SPDX-License-Identifier: 0BSD AND MIT
// Runs NVIDIA Image Scaling from the unmodified NIS_Scaler.h.
//
// The constants follow NVIDIA's NIS_Config.h, which has this license:
//
// The MIT License(MIT)
//
// Copyright(c) 2022 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files(the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and / or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions :
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//!MAGPIE EFFECT
//!VERSION 4

//!PARAMETER
//!LABEL Sharpness
//!DEFAULT 0.5
//!MIN 0
//!MAX 1
//!STEP 0.01
float sharpness;

//!TEXTURE
Texture2D INPUT;

//!TEXTURE
//!SOURCE coef_scale.dds
//!FORMAT R32G32B32A32_FLOAT
Texture2D coef_scaler;

//!TEXTURE
//!SOURCE coef_usm.dds
//!FORMAT R32G32B32A32_FLOAT
Texture2D coef_usm;

//!SAMPLER
//!FILTER LINEAR
SamplerState samplerLinearClamp;

//!PASS 1
//!DESC Scale and sharpen
//!IN INPUT, coef_scaler, coef_usm
//!OUT OUTPUT
//!BLOCK_SIZE 32, 24
//!NUM_THREADS 256
#define NIS_HLSL 1
#define NIS_SCALER 1
#define NIS_BLOCK_WIDTH MP_BLOCK_WIDTH
#define NIS_BLOCK_HEIGHT MP_BLOCK_HEIGHT
#define NIS_THREAD_GROUP_SIZE MP_NUM_THREADS_X
#define in_texture INPUT
#define out_texture OUTPUT

// The values NVScalerUpdateConfig in NVIDIA's NIS_Config.h computes for SDR.
#define slider (sharpness - 0.5f)
#define rising (slider >= 0.0f)
#define kDetectRatio (2 * 1127.f / 1024.f)
#define kDetectThres (64.0f / 1024.0f)
#define kMinContrastRatio 2.0f
#define kRatioNorm (1.0f / (10.0f - kMinContrastRatio))
#define kContrastBoost 1.0f
#define kEps (1.0f / 255.0f)
#define kSharpStartY 0.45f
#define kSharpScaleY (1.0f / (0.9f - kSharpStartY))
#define kSharpStrengthMin max(0.0f, 0.4f + slider * (rising ? 1.25f : 1.0f) * 1.2f)
#define kSharpStrengthScale (1.6f + slider * (rising ? 1.25f : 1.75f) * 1.8f - kSharpStrengthMin)
#define kSharpLimitMin max(0.1f, 0.14f + slider * (rising ? 1.25f : 1.0f) * 0.32f)
#define kSharpLimitScale (0.5f + slider * (rising ? 1.25f : 1.0f) * 0.6f - kSharpLimitMin)
#define kScaleX (1.0f / GetScale().x)
#define kScaleY (1.0f / GetScale().y)
#define kSrcNormX (GetInputPt().x)
#define kSrcNormY (GetInputPt().y)
#define kDstNormX (GetOutputPt().x)
#define kDstNormY (GetOutputPt().y)
#define kInputViewportWidth (GetInputSize().x)
#define kInputViewportHeight (GetInputSize().y)
#define kOutputViewportWidth (GetOutputSize().x)
#define kOutputViewportHeight (GetOutputSize().y)
#include "NIS_Scaler.h"

void Pass1(uint2 blockStart, uint3 threadId) {
	NVScaler(blockStart / uint2(MP_BLOCK_WIDTH, MP_BLOCK_HEIGHT), threadId.x);
}
