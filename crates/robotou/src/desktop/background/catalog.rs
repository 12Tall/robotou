//! The original paths, content digests and embedded previews share one revision.
//! Image credits and terms are in assets/workspace/NOTICE.md.
//! The first GROUP entries form the Claude collection. Fish follows.
//! A `path` that is an absolute HTTPS URL is used verbatim.
pub(super) const REVISION: &str = "a7e01f61af5e7963c1616cca8bd4101ec5d959d1";
pub(super) const GROUP: usize = 5;
pub(super) const SOURCES: [&str; 2] = ["Claude", "蓝色大肥鱼"];

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Landscape(f32, bool),
    Full,
    Portrait,
}

#[derive(Clone, Copy)]
pub(super) struct Picture<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub thumbnail: &'a [u8],
    pub sha256: &'a str,
    pub bytes: usize,
    pub size: (u32, u32),
    pub layout: Layout,
}

pub(super) const PICTURES: &[Picture<'static>] = &[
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
    // 蓝色大肥鱼.com, @MX1951, CC0 1.0.
    Picture {
        name: "Whale coast",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/fe/fe676e2dce94b1d562e821a15e8eb21c2cfbc261d25cc630b610a0eefe80c107.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_sea.webp"),
        sha256: "fe676e2dce94b1d562e821a15e8eb21c2cfbc261d25cc630b610a0eefe80c107",
        bytes: 2208871,
        size: (1448, 1086),
        layout: Layout::Landscape(0.71, false),
    },
    Picture {
        name: "Whale friends",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/a5/a5051bf01a700be27b65a5529c1099db4e6ee27cb3a2093e41a807391aba840d.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_plush.webp"),
        sha256: "a5051bf01a700be27b65a5529c1099db4e6ee27cb3a2093e41a807391aba840d",
        bytes: 2234751,
        size: (1086, 1448),
        layout: Layout::Full,
    },
    Picture {
        name: "Cookie break",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/92/925e3c3f7157e1d85f4379862b7c0c21daf8f3015bec28d44688a2b7e4dc9de9.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_cookie.webp"),
        sha256: "925e3c3f7157e1d85f4379862b7c0c21daf8f3015bec28d44688a2b7e4dc9de9",
        bytes: 2227768,
        size: (1086, 1448),
        layout: Layout::Full,
    },
    Picture {
        name: "Coffee and code",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/16/1677443ac7e41dcd67f8b0333d04b0b99034aab588455314a2b50693ef28fb47.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_desk.webp"),
        sha256: "1677443ac7e41dcd67f8b0333d04b0b99034aab588455314a2b50693ef28fb47",
        bytes: 1935485,
        size: (1402, 1122),
        layout: Layout::Landscape(0.5, false),
    },
    Picture {
        name: "Blue headphones",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/2f/2fca9b71f04224d4015b059e3206093b5d1529ed78c0b9c938a3715fb39e63e2.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_hoodie.webp"),
        sha256: "2fca9b71f04224d4015b059e3206093b5d1529ed78c0b9c938a3715fb39e63e2",
        bytes: 1573887,
        size: (1024, 1536),
        layout: Layout::Full,
    },
];
