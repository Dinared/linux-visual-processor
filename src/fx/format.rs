//! Texture formats MagpieFX can name.

use ash::vk;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub name: &'static str,
    pub vk: vk::Format,
    /// HLSL element type when sampled / when written.
    pub srv: &'static str,
    pub uav: &'static str,
}

macro_rules! formats {
    ($($name:ident $vk:ident $srv:literal $uav:literal;)*) => {
        const FORMATS: &[Format] = &[$(Format {
            name: stringify!($name), vk: vk::Format::$vk, srv: $srv, uav: $uav,
        }),*];
    };
}

formats! {
    R32G32B32A32_FLOAT R32G32B32A32_SFLOAT "float4" "float4";
    R16G16B16A16_FLOAT R16G16B16A16_SFLOAT "float4" "float4";
    R16G16B16A16_UNORM R16G16B16A16_UNORM "float4" "unorm float4";
    R16G16B16A16_SNORM R16G16B16A16_SNORM "float4" "snorm float4";
    R32G32_FLOAT R32G32_SFLOAT "float2" "float2";
    R10G10B10A2_UNORM A2B10G10R10_UNORM_PACK32 "float4" "unorm float4";
    R11G11B10_FLOAT B10G11R11_UFLOAT_PACK32 "float3" "float3";
    R8G8B8A8_UNORM R8G8B8A8_UNORM "float4" "unorm float4";
    R8G8B8A8_SNORM R8G8B8A8_SNORM "float4" "snorm float4";
    R16G16_FLOAT R16G16_SFLOAT "float2" "float2";
    R16G16_UNORM R16G16_UNORM "float2" "unorm float2";
    R16G16_SNORM R16G16_SNORM "float2" "snorm float2";
    R32_FLOAT R32_SFLOAT "float" "float";
    R8G8_UNORM R8G8_UNORM "float2" "unorm float2";
    R8G8_SNORM R8G8_SNORM "float2" "snorm float2";
    R16_FLOAT R16_SFLOAT "float" "float";
    R16_UNORM R16_UNORM "float" "unorm float";
    R16_SNORM R16_SNORM "float" "snorm float";
    R8_UNORM R8_UNORM "float" "unorm float";
    R8_SNORM R8_SNORM "float" "snorm float";
}

pub fn by_name(name: &str) -> Option<Format> {
    FORMATS.iter().find(|f| f.name == name).copied()
}

pub fn rgba8() -> Format {
    by_name("R8G8B8A8_UNORM").unwrap()
}
