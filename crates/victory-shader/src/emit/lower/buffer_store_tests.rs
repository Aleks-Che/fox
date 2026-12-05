//! Unit and GPU execution tests for partial-channel typed and `_d16_hi`
//! sub-dword buffer stores.

use super::tests::{S_ENDPGM, lower_with};
use crate::ShaderError;
use crate::native::{ResourceType, RootParam, RootType, UsedResource};

fn table_uav_layout() -> Vec<RootParam> {
    vec![RootParam {
        root: RootType::Table,
        table_offset_dwords: 0,
        sgprs: 1,
        base_register: 0,
        user_data: 0,
        slot: 0,
    }]
}

fn table_uav_used(stride: u32) -> Vec<UsedResource> {
    vec![UsedResource {
        kind: ResourceType::Uav,
        root: RootType::Table,
        table_offset_dwords: 0,
        lower_bound: 0,
        stride,
        dwords: 4,
        user_data: 0,
        slot: 0,
    }]
}

#[test]
fn partial_typed_and_indexed_subword_buffer_stores_lower_and_validate() {
    let layout = table_uav_layout();
    // Partial-channel typed buffer stores (32-bit x/xy/xyz, d16 x/xy/xyz, d16_hi_x).
    for op in [0x004u32, 0x005, 0x006, 0x084, 0x085, 0x086, 0x027] {
        let words = [
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
            0x7E02_02F2, // v_mov_b32 v1, 1.0
            0x7E04_02F0, // v_mov_b32 v2, 0.5
            0x7E06_0280, // v_mov_b32 v3, 0
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0xE000_2000 | (op << 18),
            0x8002_0100, // buffer_store_format_* v[1..], v0, s[8:11], 0 idxen
            S_ENDPGM,
        ];
        let emitted = lower_with(&words, layout.clone(), table_uav_used(0))
            .unwrap_or_else(|e| panic!("typed store op {op:#x} failed: {e}"));
        assert!(!emitted.dxil.is_empty());
        #[cfg(windows)]
        if let Ok(mut v) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut emitted.dxil.clone())
                .unwrap_or_else(|e| panic!("typed store op {op:#x} invalid DXIL: {e}"));
        }
    }
    // Indexed byte/short (and _d16_hi) stores into a structured UAV (stride 8).
    for (op, off) in [(0x018u32, 1u32), (0x019, 3), (0x01a, 2), (0x01b, 6)] {
        let words = [
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
            0x7E02_0285, // v_mov_b32 v1, 5
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0xE000_2000 | (op << 18) | off,
            0x8002_0100, // buffer_store_{byte,short}* v1, v0, s[8:11], 0 idxen offset:off
            S_ENDPGM,
        ];
        let emitted = lower_with(&words, layout.clone(), table_uav_used(8))
            .unwrap_or_else(|e| panic!("indexed subword store op {op:#x} failed: {e}"));
        assert!(!emitted.dxil.is_empty());
        #[cfg(windows)]
        if let Ok(mut v) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut emitted.dxil.clone())
                .unwrap_or_else(|e| panic!("indexed subword store op {op:#x} invalid DXIL: {e}"));
        }
    }
}

#[test]
fn typed_buffer_store_refuses_nonzero_soffset() {
    let words = [
        0xBE84_0300, // s_mov_b32 s4, s0
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
        0x7E02_02F2, // v_mov_b32 v1, 1.0
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0xE000_2000 | (0x004 << 18),
        0x8402_0100, // buffer_store_format_x v1, v0, s[8:11], 4 idxen
        S_ENDPGM,
    ];
    assert!(matches!(
        lower_with(&words, table_uav_layout(), table_uav_used(0)),
        Err(ShaderError::Unsupported {
            what: "a typed buffer store at an offset",
            ..
        })
    ));
}

#[test]
fn straddling_half_and_soffset_structured_stores_lower_and_validate() {
    let layout = table_uav_layout();
    // Static offset 3 (straddling dword boundary), dynamic offen, and soffset = 8.
    let cases = [
        (0xE000_2000 | (0x01a << 18) | 3, 0x8002_0100),
        (0xE000_3000 | (0x01a << 18), 0x8002_0102),
        (0xE000_2000 | (0x018 << 18), 0x8802_0100),
    ];
    for (w0, w1) in cases {
        let words = [
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
            0x7E02_0285, // v_mov_b32 v1, 5
            0x7E04_0300, // v_mov_b32 v2, v0
            0x7E06_0283, // v_mov_b32 v3, 3
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            w0,
            w1,
            S_ENDPGM,
        ];
        let emitted = lower_with(&words, layout.clone(), table_uav_used(8))
            .unwrap_or_else(|e| panic!("store ({w0:#x}, {w1:#x}) failed: {e}"));
        assert!(!emitted.dxil.is_empty());
        #[cfg(windows)]
        if let Ok(mut v) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut emitted.dxil.clone())
                .unwrap_or_else(|e| panic!("store ({w0:#x}, {w1:#x}) invalid DXIL: {e}"));
        }
    }
}

#[cfg(windows)]
#[test]
fn partial_typed_and_d16_hi_buffer_stores_execute_on_gpu() {
    use crate::dxbc::Container;
    use crate::emit::host::{Dispatch, Host, Root, View};
    use crate::emit::{VIEW_INTEGER, emit};
    use crate::native::{ComputeIo, HwStage, NativeProgram, StageIo};
    use crate::{io, ir, resource, structure};
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R16G16B16A16_UINT, DXGI_FORMAT_R32G32B32A32_FLOAT,
        DXGI_FORMAT_R32G32B32A32_UINT,
    };

    let build_cs = |words: &[u32], stride: u32| {
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 8,
            layout: table_uav_layout(),
            used: table_uav_used(stride),
            io: StageIo::Cs(ComputeIo {
                threads: [1, 1, 1],
                rsrc2: 0,
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let empty = crate::dxbc::build(&[]);
        let c = Container::parse(&empty).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        emit(&c, &native, &p, &st, &io, &res).unwrap()
    };

    // 1. buffer_store_format_xy (0x005) writing (0x3F80_0000, 0x3F00_0000) to element 0.
    // On R32G32B32A32_FLOAT: writes (1.0, 0.5) and preserves (.z, .w).
    // On R32G32B32A32_UINT: writes (0x3F80_0000, 0x3F00_0000) and preserves (.z, .w)
    // bit-exact even when .z/.w hold NaN / non-normal bit patterns.
    let xy_shader = build_cs(
        &[
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
            0x7E02_02F2, // v_mov_b32 v1, 1.0 (0x3F80_0000)
            0x7E04_02F0, // v_mov_b32 v2, 0.5 (0x3F00_0000)
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0xE000_2000 | (0x005 << 18),
            0x8002_0100, // buffer_store_format_xy v[1:2], v0, s[8:11], 0 idxen
            S_ENDPGM,
        ],
        0,
    );

    // 2. buffer_store_format_d16_hi_x (0x027) writing high 16 bits (0x002A) to .x,
    // preserving .y, .z, .w bit-exact on R16G16B16A16_UINT.
    let d16_hi_shader = build_cs(
        &[
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
            0x7E02_02FF,
            0x002A_BEEF, // v_mov_b32 v1, 0x002A_BEEF (high half = 0x002A)
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0xE000_2000 | (0x027 << 18),
            0x8002_0100, // buffer_store_format_d16_hi_x v1, v0, s[8:11], 0 idxen
            S_ENDPGM,
        ],
        0,
    );

    // 3. buffer_store_short_d16_hi (0x01b) writing high 16 bits (0xABCD) at byte offset 3
    // (straddling dwords 0 and 1) in a stride-8 structured UAV.
    let short_hi_shader = build_cs(
        &[
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
            0x7E02_02FF,
            0xABCD_1234, // v_mov_b32 v1, 0xABCD_1234 (high half = 0xABCD)
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0xE000_2000 | (0x01b << 18) | 3,
            0x8002_0100, // buffer_store_short_d16_hi v1, v0, s[8:11], 0 idxen offset:3
            S_ENDPGM,
        ],
        8,
    );

    let _one = crate::emit::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    for (backend, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {backend} device; skipped");
            continue;
        };

        // Float partial typed store: preserves .z (2.0) and .w (4.0).
        let init_f = [
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            2.0f32.to_bits(),
            4.0f32.to_bits(),
        ];
        let (root, pso) = host.compute_pipeline(&xy_shader).unwrap();
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![
                        (0, Root::Constants(vec![0; xy_shader.user_data_dwords().max(1) as usize])),
                        (1, Root::View { srv: true, data: vec![16] }),
                    ],
                    views: &[View::TypedUav {
                        data: &init_f,
                        format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                        elem_bytes: 16,
                    }],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{backend} float xy: {e}"));
        assert_eq!(
            out[0],
            [
                1.0f32.to_bits(),
                0.5f32.to_bits(),
                2.0f32.to_bits(),
                4.0f32.to_bits(),
            ],
            "{backend} float partial typed store mismatch"
        );

        // Integer partial typed store: preserves .z/.w NaN-shaped bit patterns bit-exact.
        let init_u = [0u32, 0u32, 0x7FC0_1234, 0xFFFF_FFFE];
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![
                        (0, Root::Constants(vec![0; xy_shader.user_data_dwords().max(1) as usize])),
                        (1, Root::View { srv: true, data: vec![16 | VIEW_INTEGER] }),
                    ],
                    views: &[View::TypedUav {
                        data: &init_u,
                        format: DXGI_FORMAT_R32G32B32A32_UINT,
                        elem_bytes: 16,
                    }],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{backend} uint xy: {e}"));
        assert_eq!(
            out[0],
            [0x3F80_0000, 0x3F00_0000, 0x7FC0_1234, 0xFFFF_FFFE],
            "{backend} uint partial typed store mismatch"
        );

        // d16_hi_x partial typed store on R16G16B16A16_UINT: replaces only .x with 0x002A.
        let init_u16 = [0x2222_1111u32, 0x4444_3333u32];
        let (root_hi, pso_hi) = host.compute_pipeline(&d16_hi_shader).unwrap();
        let out = host
            .dispatch(
                &root_hi,
                &pso_hi,
                &Dispatch {
                    roots: vec![
                        (0, Root::Constants(vec![0; d16_hi_shader.user_data_dwords().max(1) as usize])),
                        (1, Root::View { srv: true, data: vec![8 | VIEW_INTEGER] }),
                    ],
                    views: &[View::TypedUav {
                        data: &init_u16,
                        format: DXGI_FORMAT_R16G16B16A16_UINT,
                        elem_bytes: 8,
                    }],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{backend} d16_hi_x: {e}"));
        assert_eq!(
            out[0],
            [0x2222_002A, 0x4444_3333],
            "{backend} d16_hi_x partial typed store mismatch"
        );

        // buffer_store_short_d16_hi straddling byte offset 3 into a raw/structured UAV.
        let (root_s, pso_s) = host.compute_pipeline(&short_hi_shader).unwrap();
        let out = host
            .dispatch(
                &root_s,
                &pso_s,
                &Dispatch {
                    roots: vec![(
                        0,
                        Root::Constants(vec![0; short_hi_shader.user_data_dwords().max(1) as usize]),
                    )],
                    views: &[View::RawUav(2)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{backend} short_d16_hi: {e}"));
        // Low byte (0xCD) lands in byte 3 of dword 0; high byte (0xAB) lands in byte 0 of dword 1.
        assert_eq!(
            out[0],
            [0xCD00_0000, 0x0000_00AB],
            "{backend} short_d16_hi straddling store mismatch"
        );
    }
}
