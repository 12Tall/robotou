//! The original paths, content digests and embedded previews share one revision.
//! Image credits and terms are in assets/workspace/NOTICE.md.
//! The first GROUP entries form the Claude collection. Fish follows.
//! A `path` that is an absolute HTTPS URL is used verbatim.
pub(super) const REVISION: &str = "a7e01f61af5e7963c1616cca8bd4101ec5d959d1";
pub(super) const GROUP: usize = 4;
pub(super) const SOURCES: [&str; 3] = ["Claude", "蓝色大肥鱼", "极简壁纸"];

/// Reject square and near-square art as well as portrait shots.
pub(super) fn landscape(width: u32, height: u32) -> bool {
    height > 0 && u64::from(width) * 5 >= u64::from(height) * 6
}

#[derive(Clone, Copy)]
pub(super) struct Picture<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub thumbnail: &'a [u8],
    pub sha256: &'a str,
    pub bytes: usize,
    pub size: (u32, u32),
    pub center: f32,
    pub flip: bool,
}

impl Picture<'_> {
    pub(super) fn imported(&self) -> bool {
        self.path == "local"
    }

    pub(super) fn is_wallpaper(&self) -> bool {
        super::minimal::key(self.path).as_deref() == Some(self.sha256)
    }
}

pub(super) const PICTURES: &[Picture<'static>] = &[
    Picture {
        name: "Night shift",
        path: "re0/mv_serious.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_serious.webp"),
        sha256: "a85910abc9ebd80668f8f22cc9ab7b41bca8d6eccb1de8c1635acc56dcf008ef",
        bytes: 2294147,
        size: (1536, 1024),
        center: 0.373, flip: true,
    },
    Picture {
        name: "Sunset terrace",
        path: "re0/mv_keyvisual.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_keyvisual.webp"),
        sha256: "6bc48a5e040c8320f758f3492ba22639a6f8c3649b4468eb7b588a50ec11bf4b",
        bytes: 2555110,
        size: (1536, 1024),
        center: 0.59, flip: false,
    },
    Picture {
        name: "Evening journal",
        path: "re0/mv_diary.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_diary.webp"),
        sha256: "b347b60f57e022498ab0344b65e49a1db7295e51ec47e86f50846bc0903f6663",
        bytes: 2481544,
        size: (1536, 1024),
        center: 0.294, flip: true,
    },
    Picture {
        name: "Sunlit studio",
        path: "re0/mv_aesthetic.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/mv_aesthetic.webp"),
        sha256: "05b1f4e7a46e23bd2eeddc09a7c2a3cb8fc0a91d504f3778225a2b52b88bf129",
        bytes: 2542138,
        size: (1536,1024),
        center: 0.64,
        flip: false,
    },
    // 蓝色大肥鱼.com, @MX1951, CC0 1.0.
    Picture {
        name: "Whale coast",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/fe/fe676e2dce94b1d562e821a15e8eb21c2cfbc261d25cc630b610a0eefe80c107.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_sea.webp"),
        sha256: "fe676e2dce94b1d562e821a15e8eb21c2cfbc261d25cc630b610a0eefe80c107",
        bytes: 2208871,
        size: (1448, 1086),
        center: 0.71, flip: false,
    },
    Picture {
        name: "Coffee and code",
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/16/1677443ac7e41dcd67f8b0333d04b0b99034aab588455314a2b50693ef28fb47.png",
        thumbnail: include_bytes!("../../../../../assets/workspace/fish_desk.webp"),
        sha256: "1677443ac7e41dcd67f8b0333d04b0b99034aab588455314a2b50693ef28fb47",
        bytes: 1935485,
        size: (1402, 1122),
        center: 0.5, flip: false,
    },
];

// Previous fixed pictures are eligible for one-time backfill only. They
// have no bundled preview and never enter the desktop gallery.
pub(super) const RETIRED: &[Picture<'static>] = &[
    Picture {
        path: "full-body/pose_headphones.png",
        sha256: "5465d7980fa038e9539ee739ee27ec3b88318f7ea8b84467a8aaade315007d37",
        bytes: 2366898,
        size: (1024, 1536),
        thumbnail: &[],
        ..PICTURES[0]
    },
    Picture {
        path: "re0/react_gentle.png",
        sha256: "d19c6141b56fc2fa9509b74153f83eec0b00dae236627aff73d4a3603e97b4e1",
        bytes: 2738944,
        size: (1254, 1254),
        thumbnail: &[],
        ..PICTURES[0]
    },
    Picture {
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/a5/a5051bf01a700be27b65a5529c1099db4e6ee27cb3a2093e41a807391aba840d.png",
        sha256: "a5051bf01a700be27b65a5529c1099db4e6ee27cb3a2093e41a807391aba840d",
        bytes: 2234751,
        size: (1086, 1448),
        thumbnail: &[],
        ..PICTURES[0]
    },
    Picture {
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/92/925e3c3f7157e1d85f4379862b7c0c21daf8f3015bec28d44688a2b7e4dc9de9.png",
        sha256: "925e3c3f7157e1d85f4379862b7c0c21daf8f3015bec28d44688a2b7e4dc9de9",
        bytes: 2227768,
        size: (1086, 1448),
        thumbnail: &[],
        ..PICTURES[0]
    },
    Picture {
        path: "https://img.xn--pssy23gqgbz2d718b.com/originals/2f/2fca9b71f04224d4015b059e3206093b5d1529ed78c0b9c938a3715fb39e63e2.png",
        sha256: "2fca9b71f04224d4015b059e3206093b5d1529ed78c0b9c938a3715fb39e63e2",
        bytes: 1573887,
        size: (1024, 1536),
        thumbnail: &[],
        ..PICTURES[0]
    },
];
