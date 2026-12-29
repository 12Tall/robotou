registry! {
    Sum => "sum"(Dynamic) -> Number,
    Dot => "dot"(Dynamic, Dynamic) -> Number,
    Mean => "mean"(Dynamic) -> Number,
    Variance => "variance"(Dynamic, I32) -> Number,
    Stddev => "stddev"(Dynamic, I32) -> Number,
    Matmul => "matmul"(Dynamic, Dynamic, I32, I32, I32) -> Dynamic,
    Solve => "solve"(Dynamic, Dynamic) -> Dynamic,
    Fft => "fft"(Dynamic, Dynamic) -> Dynamic,
    Ifft => "ifft"(Dynamic, Dynamic) -> Dynamic,
    Trapezoid => "trapezoid"(Dynamic, Dynamic) -> Number,
    Interpolate => "interpolate"(Dynamic, Dynamic, Number) -> Number,
}
