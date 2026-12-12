//! Two presented planes as one image: the console's display puts the second
//! (the interface) over the first (the scene), each scaled to the screen.
//! Grand Theft Auto VI presents so on Series S.

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR, s};

use crate::host::Host;

// The root signature is made by `root_signature`, not taken from the shader:
// under Wine `D3DCompile` is vkd3d-shader's, which embeds no `[RootSignature]`.
pub(crate) const SOURCE: &str = r#"
Texture2D<float4> scene : register(t0);
Texture2D<float4> over : register(t1);
SamplerState smooth_ : register(s0);
// `single`: one plane (the picture fitted into bars or exposure-only): no interface over it.
// `exposure_mul`: 2^EV brightness on the scene in linear light (1.0 = off);
// the interface plane is never multiplied, so the HUD keeps its brightness.
// `paper_white_nits`: SDR interface white level in nits when presenting HDR10.
// `flags`: bit 0 = HDR10 PQ scene/output, bit 1 = `over` is SDR sRGB/BT.709 needing BT.2020/PQ conversion.
cbuffer Fit : register(b0) {
    float2 span;
    uint fitted;
    uint single;
    float exposure_mul;
    float paper_white_nits;
    uint flags;
};
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
float3 pq_to_linear(float3 pq) {
    float3 p = pow(max(pq, 0.0), 1.0 / 78.84375);
    float3 num = max(p - 0.8359375, 0.0);
    float3 den = max(18.8515625 - 18.6875 * p, 1e-6);
    return pow(num / den, 1.0 / 0.1593017578125) * 10000.0;
}
float3 linear_to_pq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
float3 bt709_to_bt2020(float3 c) {
    return float3(
        0.6274039 * c.r + 0.3292830 * c.g + 0.0433131 * c.b,
        0.0690973 * c.r + 0.9195404 * c.g + 0.0113623 * c.b,
        0.0163914 * c.r + 0.0880133 * c.g + 0.8955953 * c.b
    );
}
float4 ps(V v) : SV_Target {
    float2 uv = v.uv;
    if (fitted != 0) {
        float2 offset = (1 - span) * 0.5;
        if (any(uv < offset) || any(uv > offset + span)) return float4(0, 0, 0, 1);
        uv = (uv - offset) / span;
    }
    float4 s = scene.SampleLevel(smooth_, uv, 0);
    if ((flags & 1u) != 0u) {
        if (single != 0) {
            if (exposure_mul != 1.0) {
                s.rgb = linear_to_pq(pq_to_linear(s.rgb) * exposure_mul);
            }
            return float4(saturate(s.rgb), 1);
        }
        float4 o = over.SampleLevel(smooth_, uv, 0);
        if (exposure_mul == 1.0 && all(o == 0.0)) {
            return float4(saturate(s.rgb), 1);
        }
        float3 s_nits = pq_to_linear(s.rgb) * exposure_mul;
        float3 o_nits;
        if ((flags & 2u) != 0u) {
            float3 lin709 = pow(saturate(o.rgb), 2.2);
            o_nits = bt709_to_bt2020(lin709) * paper_white_nits;
        } else {
            o_nits = pq_to_linear(o.rgb);
        }
        float a = saturate(o.a);
        return float4(linear_to_pq(o_nits + s_nits * (1.0 - a)), 1);
    }
    // Brightness in linear light (not gamma-space, which would shift the
    // midtones): decode, multiply, re-encode. +EV clips highlights, -EV goes
    // to black, as on the console's own exposure control.
    if (exposure_mul != 1.0) {
        s.rgb = pow(max(s.rgb, 0.0), 2.2) * exposure_mul;
        s.rgb = pow(saturate(s.rgb), 1.0 / 2.2);
    }
    // (Blended over itself the picture came out rgb * (2 - alpha): up to
    // twice as bright where the title leaves its alpha below one.)
    float4 o = single != 0 ? float4(0, 0, 0, 0) : over.SampleLevel(smooth_, uv, 0);
    return float4(saturate(o.rgb + s.rgb * (1 - saturate(o.a))), 1);
}
"#;

/// User brightness of the final picture, in EV (`VICTORY_EXPOSURE=<-2..2>`),
/// read once at startup. 0 (the default) leaves the picture as the title made
/// it. Applied to the scene plane in linear light by the composer; the
/// interface plane keeps its own brightness. Not the FSR `pre_exposure` input.
pub(crate) fn exposure_ev() -> f32 {
    static EV: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *EV.get_or_init(|| parse_exposure(std::env::var("VICTORY_EXPOSURE").ok().as_deref()))
}

/// Parse and clamp the exposure setting: `-2..+2` EV, malformed/unset → 0.
fn parse_exposure(raw: Option<&str>) -> f32 {
    raw.and_then(|v| v.trim().parse::<f32>().ok())
        .map(|ev| ev.clamp(-2.0, 2.0))
        .unwrap_or(0.0)
}

/// Whether the exposure post-pass changes the picture (|EV| above a hair).
pub(crate) fn exposure_active() -> bool {
    exposure_ev().abs() > 1e-4
}

/// The linear-light multiplier the composer applies to the scene: 2^EV.
fn exposure_mul() -> f32 {
    exposure_ev().exp2()
}

pub(crate) fn fit_span(source: (u32, u32), output: (u32, u32)) -> [f32; 2] {
    let (source_width, source_height) = (source.0 as f32, source.1 as f32);
    let (output_width, output_height) = (output.0 as f32, output.1 as f32);
    let source_aspect = source_width / source_height;
    let output_aspect = output_width / output_height;
    if source_aspect > output_aspect {
        [1.0, output_aspect / source_aspect]
    } else {
        [source_aspect / output_aspect, 1.0]
    }
}

/// Where a picture fitted by `span` lies in an output of `size`: top,
/// left, width, height in pixels, as the pixel shader places it.
pub(crate) fn fit_rect(span: [f32; 2], (width, height): (u32, u32)) -> [u32; 4] {
    let w = ((span[0] * width as f32).round() as u32).min(width);
    let h = ((span[1] * height as f32).round() as u32).min(height);
    [(height - h) / 2, (width - w) / 2, w, h]
}

pub(crate) struct Composer {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    views: Vec<ID3D12DescriptorHeap>,
    step: u32,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Composer {}
// SAFETY: as above.
unsafe impl Sync for Composer {}

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<Vec<u8>> {
    crate::host::compile(SOURCE, entry, target)
}

/// Flags passed to the composer pixel shader (`cbuffer Fit::flags`).
/// Bit 0: HDR10 PQ scene/output.
/// Bit 1: overlay plane is SDR sRGB/BT.709 needing BT.2020/PQ conversion at paper white.
fn compose_flags(hdr: bool, single: bool, over_format: DXGI_FORMAT) -> u32 {
    if !hdr {
        return 0;
    }
    let sdr_overlay = !single && over_format != DXGI_FORMAT_R10G10B10A2_UNORM;
    1 | if sdr_overlay { 2 } else { 0 }
}

/// The composer's root signature: the two planes as a table of two SRVs at
/// t0 for the pixel shader, seven root constants at b0 (`Fit`), and a linear,
/// clamping sampler at s0.
fn root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let range = D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 2,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
        OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
    };
    let params = [
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 { NumDescriptorRanges: 1, pDescriptorRanges: &range },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 7 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
        MipLODBias: 0.0,
        MaxAnisotropy: 16,
        ComparisonFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
        BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_WHITE,
        MinLOD: 0.0,
        MaxLOD: D3D12_FLOAT32_MAX,
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 1,
                pStaticSamplers: &sampler,
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    let mut error: Option<ID3DBlob> = None;
    // SAFETY: `desc` points at the live `params`, `range` and `sampler`; the
    // blobs are read in full before they are released.
    unsafe {
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(error.GetBufferPointer().cast::<u8>(), error.GetBufferSize());
                tracing::warn!("two-plane composer root signature: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

impl Composer {
    pub(crate) fn new(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        let (vs, ps) = (
            compile(s!("vs"), s!("vs_5_1"))?,
            compile(s!("ps"), s!("ps_5_1"))?,
        );
        // SAFETY: the programs' own bytes, alive through the calls.
        unsafe {
            let device = &host.device;
            let root = root_signature(device)?;
            let code = |b: &[u8]| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.as_ptr().cast(),
                BytecodeLength: b.len(),
            };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0].RenderTargetWriteMask =
                D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let pso = device.CreateGraphicsPipelineState(&desc)?;
            Ok(Composer {
                root,
                pso,
                views: Vec::new(),
                step: device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
            })
        }
    }

    /// Each presenter command-list slot owns its own pair of SRVs. The swap
    /// chain may have several outstanding presents; the slot is selected by
    /// the completion fence, and its descriptors are only overwritten on reuse.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        planes: [(&ID3D12Resource, DXGI_FORMAT); 2],
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        span: [f32; 2],
    ) -> windows::core::Result<()> {
        while self.views.len() <= slot {
            let heap = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })?
            };
            self.views.push(heap);
        }
        let views = &self.views[slot];
        // SAFETY: an open list; the views are made in slots no frame in flight
        // reads; live textures.
        unsafe {
            let (cpu, gpu) = (
                views.GetCPUDescriptorHandleForHeapStart(),
                views.GetGPUDescriptorHandleForHeapStart(),
            );
            for (i, plane) in planes.iter().enumerate() {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: cpu.ptr + (i * self.step as usize),
                };
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: plane.1,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                };
                host.device
                    .CreateShaderResourceView(Some(plane.0), Some(&desc), at);
            }
            let rtv = host.rtv(Some(back), None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetGraphicsRootDescriptorTable(0, gpu);
            // One plane given as both (the picture fitted into bars, with no
            // interface plane): none is blended over it.
            let single = planes[0].0.as_raw() == planes[1].0.as_raw();
            let flags = compose_flags(crate::hdr::hdr_active(), single, planes[1].1);
            let fit = [
                span[0].to_bits(),
                span[1].to_bits(),
                u32::from(span != [1.0, 1.0]),
                u32::from(single),
                exposure_mul().to_bits(),
                crate::hdr::paper_white().to_bits(),
                flags,
            ];
            list.SetGraphicsRoot32BitConstants(1, fit.len() as u32, fit.as_ptr().cast(), 0);
            list.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            );
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }]);
            list.DrawInstanced(3, 1, 0, 0);
        }
        Ok(())
    }
}

/// Select a legal float-sampled view of a display plane, preserving a typed
/// resource's format. Typeless resources use the corresponding display type.
pub(crate) fn view(d: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.DepthOrArraySize != 1
        || d.SampleDesc.Count != 1
        || d.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
    {
        return None;
    }
    match d.Format.0 {
        9 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        23 => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        27 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        90 => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        10 | 11 | 13 | 24 | 26 | 28 | 29 | 31 | 67 | 87 | 91 => Some(d.Format),
        _ => None,
    }
}

#[cfg(test)]
mod exposure_tests {
    use super::*;

    #[test]
    fn exposure_parses_clamps_and_defaults_to_off() {
        assert_eq!(parse_exposure(None), 0.0);
        assert_eq!(parse_exposure(Some("")), 0.0);
        assert_eq!(parse_exposure(Some("not-a-number")), 0.0);
        assert_eq!(parse_exposure(Some(" 0.5 ")), 0.5);
        assert_eq!(parse_exposure(Some("-1.25")), -1.25);
        assert_eq!(parse_exposure(Some("5")), 2.0);
        assert_eq!(parse_exposure(Some("-9")), -2.0);
    }

    #[test]
    fn zero_exposure_is_the_identity_multiplier() {
        assert_eq!(parse_exposure(Some("0")).exp2(), 1.0);
        assert!(!exposure_active() || exposure_ev().abs() > 1e-4);
    }
}

#[cfg(all(test, feature = "diagnostics"))]
mod tests {
    use super::*;

    #[test]
    fn composes_scaled_premultiplied_plane_on_gpu() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping display-plane readback: no D3D12 device");
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut compositor = Composer::new(host, format).unwrap();
        let list = host.new_list().unwrap();
        let texture = |width: u64| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        // A half-red base at one resolution. The overlay at output resolution
        // contains transparent, half-opaque green and fully opaque blue pixels.
        let base = texture(1);
        let overlay = texture(3);
        let output = texture(3);
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let cmds = &list.list;
        unsafe {
            cmds.ClearRenderTargetView(host.rtv(Some(&base), None), &[0.5, 0.0, 0.0, 1.0], None);
            let overlay_rtv = host.rtv(Some(&overlay), None);
            let colors = [
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.5, 0.0, 0.5],
                [0.0, 0.0, 1.0, 1.0],
            ];
            for (i, color) in colors.iter().enumerate() {
                let rect = windows::Win32::Foundation::RECT {
                    left: i as i32,
                    right: i as i32 + 1,
                    top: 0,
                    bottom: 1,
                };
                cmds.ClearRenderTargetView(overlay_rtv, color, Some(&[rect]));
            }
            cmds.ResourceBarrier(&[
                crate::host::transition(&base, target, read),
                crate::host::transition(&overlay, target, read),
            ]);
            compositor
                .record(
                    host,
                    0,
                    cmds,
                    [(&base, format), (&overlay, format)],
                    &output,
                    (3, 1),
                    [1.0, 1.0],
                )
                .unwrap();
            cmds.ResourceBarrier(&[crate::host::transition(
                &output,
                target,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, footprint) =
                crate::capture::read_back(&host.device, cmds, &output).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(footprint.Offset as usize);
            let pixels: [u8; 12] = std::slice::from_raw_parts(start, 12).try_into().unwrap();
            buffer.Unmap(0, None);
            for (actual, expected) in pixels
                .iter()
                .zip([128, 0, 0, 255, 64, 128, 0, 255, 0, 0, 255, 255])
            {
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "unexpected composite {pixels:?}"
                );
            }
            eprintln!("D3D12 display-plane readback RGBA: {pixels:?}");
        }
    }
}

#[cfg(test)]
mod fit_tests {
    use super::{Composer, SOURCE, compile, compose_flags, fit_rect, fit_span};
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    };
    use windows::core::s;

    #[test]
    fn fits_content_inside_the_output_without_distortion() {
        let close = |actual: [f32; 2], expected: [f32; 2]| {
            assert!((actual[0] - expected[0]).abs() < 1e-6);
            assert!((actual[1] - expected[1]).abs() < 1e-6);
        };
        close(fit_span((3840, 2160), (3440, 1440)), [2560.0 / 3440.0, 1.0]);
        close(fit_span((3840, 2160), (2560, 1600)), [1.0, 0.9]);
        close(fit_span((3440, 1440), (3840, 2160)), [1.0, 32.0 / 43.0]);
        assert_eq!(fit_span((3840, 2160), (2560, 1440)), [1.0, 1.0]);
    }

    #[test]
    fn the_pictures_rectangle_in_the_output() {
        // 16:9 at 1440 rows on a 3440x1440 monitor: bars of 440 at the sides.
        assert_eq!(fit_rect(fit_span((2560, 1440), (3440, 1440)), (3440, 1440)), [0, 440, 2560, 1440]);
        // On 2560x1600: bars of 80 at the top and bottom.
        assert_eq!(fit_rect(fit_span((2560, 1440), (2560, 1600)), (2560, 1600)), [80, 0, 2560, 1440]);
        // No bars: the whole output.
        assert_eq!(fit_rect([1.0, 1.0], (2560, 1440)), [0, 0, 2560, 1440]);
    }

    #[test]
    fn compose_flags_cover_sdr_and_hdr_combinations() {
        assert_eq!(compose_flags(false, true, DXGI_FORMAT_R8G8B8A8_UNORM), 0);
        assert_eq!(compose_flags(false, false, DXGI_FORMAT_R8G8B8A8_UNORM), 0);
        assert_eq!(compose_flags(true, true, DXGI_FORMAT_R10G10B10A2_UNORM), 1);
        assert_eq!(compose_flags(true, false, DXGI_FORMAT_R8G8B8A8_UNORM), 3);
        assert_eq!(compose_flags(true, false, DXGI_FORMAT_B8G8R8A8_UNORM), 3);
        assert_eq!(compose_flags(true, false, DXGI_FORMAT_R10G10B10A2_UNORM), 1);
    }

    #[test]
    fn compose_source_matches_shader_sources() {
        assert_eq!(SOURCE, crate::shader_sources::COMPOSE);
    }

    #[test]
    fn presentation_shaders_compile() {
        compile(s!("vs"), s!("vs_5_1")).unwrap();
        compile(s!("ps"), s!("ps_5_1")).unwrap();
    }

    #[test]
    fn composer_builds_for_hdr10_format() {
        let Some(host) = crate::host::host() else {
            return;
        };
        Composer::new(host, DXGI_FORMAT_R10G10B10A2_UNORM).unwrap();
    }
}
