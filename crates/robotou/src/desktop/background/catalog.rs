//! The original paths, content digests and embedded previews share one revision.
//! Image credits and terms are in assets/workspace/NOTICE.md.
pub(super) const REVISION: &str = "a7e01f61af5e7963c1616cca8bd4101ec5d959d1";

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Landscape(f32, bool),
    Full,
    Portrait,
}

pub(super) struct Picture {
    pub name: &'static str,
    pub path: &'static str,
    pub thumbnail: &'static [u8],
    pub sha256: &'static str,
    pub bytes: usize,
    pub size: (u32, u32),
    pub layout: Layout,
}

pub(super) const PICTURES: &[Picture] = &[
    Picture {
        name: "Night shift",
        path: "re0/mv_serious.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_serious.webp"),
        sha256: "a85910abc9ebd80668f8f22cc9ab7b41bca8d6eccb1de8c1635acc56dcf008ef",
        bytes: 2294147,
        size: (1536, 1024),
        layout: Layout::Landscape(0.373, true),
    },
    Picture {
        name: "Sunset terrace",
        path: "re0/mv_keyvisual.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_keyvisual.webp"),
        sha256: "6bc48a5e040c8320f758f3492ba22639a6f8c3649b4468eb7b588a50ec11bf4b",
        bytes: 2555110,
        size: (1536, 1024),
        layout: Layout::Landscape(0.59, false),
    },
    Picture {
        name: "Evening journal",
        path: "re0/mv_diary.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_diary.webp"),
        sha256: "b347b60f57e022498ab0344b65e49a1db7295e51ec47e86f50846bc0903f6663",
        bytes: 2481544,
        size: (1536, 1024),
        layout: Layout::Landscape(0.294, true),
    },
    Picture {
        name: "Headphones",
        path: "full-body/pose_headphones.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/pose_headphones.webp"),
        sha256: "5465d7980fa038e9539ee739ee27ec3b88318f7ea8b84467a8aaade315007d37",
        bytes: 2366898,
        size: (1024, 1536),
        layout: Layout::Full,
    },
    Picture {
        name: "Gentle smile",
        path: "re0/react_gentle.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/react_gentle.webp"),
        sha256: "d19c6141b56fc2fa9509b74153f83eec0b00dae236627aff73d4a3603e97b4e1",
        bytes: 2738944,
        size: (1254, 1254),
        layout: Layout::Portrait,
    },
];
