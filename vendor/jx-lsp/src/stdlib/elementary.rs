//! Scalar transcendental functions. The discriminants are the command numbers
//! of elementary.S. The same entry is used by the VM and both Linux backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Op {
    Sin = 0,
    Cos = 1,
    Tan = 2,
    Asin = 3,
    Acos = 4,
    Atan = 5,
    Atan2 = 6,
    Exp = 7,
    Exp2 = 8,
    Expm1 = 9,
    Log = 10,
    Log2 = 11,
    Log10 = 12,
    Log1p = 13,
    Ln = 14,
}

impl Op {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Sin => "sin",
            Self::Cos => "cos",
            Self::Tan => "tan",
            Self::Asin => "asin",
            Self::Acos => "acos",
            Self::Atan => "atan",
            Self::Atan2 => "atan2",
            Self::Exp => "exp",
            Self::Exp2 => "exp2",
            Self::Expm1 => "expm1",
            Self::Log => "log",
            Self::Log2 => "log2",
            Self::Log10 => "log10",
            Self::Log1p => "log1p",
            Self::Ln => "ln",
        }
    }

    pub(crate) fn apply(self, x: f64, y: f64) -> f64 {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            eval(self as u32, x, y)
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        match self {
            Self::Sin => x.sin(),
            Self::Cos => x.cos(),
            Self::Tan => x.tan(),
            Self::Asin => x.asin(),
            Self::Acos => x.acos(),
            Self::Atan => x.atan(),
            Self::Atan2 => x.atan2(y),
            Self::Exp => x.exp(),
            Self::Exp2 => x.exp2(),
            Self::Expm1 => x.exp_m1(),
            Self::Log | Self::Ln => x.ln(),
            Self::Log2 => x.log2(),
            Self::Log10 => x.log10(),
            Self::Log1p => x.ln_1p(),
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
core::arch::global_asm!(include_str!("elementary.S"), options(raw));
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
include!("elementary_call.rs");
