# GDI+ can seek while encoding. Only send the completed PNG to the pipe.
function Write-RegionPng($bitmap) {
    $buffer = [IO.MemoryStream]::new()
    try {
        $bitmap.Save($buffer, [Drawing.Imaging.ImageFormat]::Png)
        $stdout = [Console]::OpenStandardOutput()
        $stdout.Write($buffer.GetBuffer(), 0, [int]$buffer.Length)
        $stdout.Flush()
    } finally {
        [Array]::Clear($buffer.GetBuffer(), 0, $buffer.Capacity)
        $buffer.Dispose()
    }
}
