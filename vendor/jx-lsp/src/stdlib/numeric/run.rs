// Shared input validation, operation dispatch and publication checks.
pub(crate) trait Inputs {
    fn snapshot(&self, index: usize) -> Result<Vec<f64>>;
    fn int(&self, index: usize) -> Option<i32>;
    fn number(&self, index: usize) -> Result<f64>;
}

pub(crate) enum Output {
    Scalar(f64),
    Vector(Vec<f64>),
    Spectrum(Vec<f64>, Vec<f64>),
}

impl Op {
    pub(crate) fn run(self, input: &impl Inputs) -> Result<Output> {
        let dimension = |i| {
            input
                .int(i)
                .filter(|n| *n > 0)
                .map(|n| n as usize)
                .ok_or("matrix dimensions must be positive i32 values")
        };
        let check = |v: &[f64]| {
            if v.iter().all(|n| n.is_finite()) {
                Ok(())
            } else {
                Err("non-finite numeric result")
            }
        };
        let array = |v: Vec<f64>| {
            check(&v)?;
            Ok(Output::Vector(v))
        };
        let finite = |x: f64| {
            check(&[x])?;
            Ok(Output::Scalar(x))
        };
        let x = input.snapshot(0)?;
        let y = || input.snapshot(1);
        match self {
            Self::Sum => finite(statistics::sum(x.into_iter())),
            Self::Dot => finite(statistics::dot(&x, &y()?)?),
            Self::Mean => finite(statistics::mean(&x)?),
            Self::Variance | Self::Stddev => {
                let Some(ddof) = input.int(1) else {
                    return Err("ddof must be an i32");
                };
                let ddof =
                    usize::try_from(ddof).map_err(|_| "expected 0 <= ddof < sample length")?;
                finite(statistics::dispersion(&x, ddof, self == Self::Stddev)?)
            }
            Self::Trapezoid => finite(statistics::trapezoid(&x, &y()?)?),
            Self::Interpolate => finite(statistics::interpolate(&x, &y()?, input.number(2)?)?),
            Self::Matmul => array(matrix::multiply(
                &x,
                &y()?,
                dimension(2)?,
                dimension(3)?,
                dimension(4)?,
            )?),
            Self::Solve => array(matrix::solve(x, y()?)?),
            Self::Fft | Self::Ifft => {
                let (real, imag) = transform::transform(&x, &y()?, self == Self::Ifft)?;
                check(&real)?;
                check(&imag)?;
                Ok(Output::Spectrum(real, imag))
            }
        }
    }
}
