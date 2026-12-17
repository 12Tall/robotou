# No arguments, clipboard, image files, or desktop-wide snapshots. Only the
# rectangle dragged on this overlay is copied, after the overlay is gone.
$ErrorActionPreference = 'Stop'
try {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    Add-Type -Namespace Robotou -Name Display -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll")]
public static extern System.IntPtr SetThreadDpiAwarenessContext(System.IntPtr context);
'@
    if ([Robotou.Display]::SetThreadDpiAwarenessContext([IntPtr](-4)) -eq [IntPtr]::Zero) { exit 2 }
    $form = New-Object Windows.Forms.Form
    $form.FormBorderStyle = 'None'
    $form.StartPosition = 'Manual'
    $form.AutoScaleMode = 'None'
    $form.Bounds = [Windows.Forms.SystemInformation]::VirtualScreen
    $form.BackColor = [Drawing.Color]::Black
    $form.Opacity = 0.22
    $form.ShowInTaskbar = $false
    $form.TopMost = $true
    $form.Cursor = [Windows.Forms.Cursors]::Cross
    $script:start = $null
    $script:box = [Drawing.Rectangle]::Empty
    $script:accepted = $false
    function Update-Box($p) {
        $a = $script:start
        $script:box = [Drawing.Rectangle]::FromLTRB(
            [Math]::Min($a.X,$p.X), [Math]::Min($a.Y,$p.Y),
            [Math]::Max($a.X,$p.X), [Math]::Max($a.Y,$p.Y))
    }
    $form.Add_KeyDown({ if ($_.KeyCode -eq 'Escape') { $form.Close() } })
    $form.Add_MouseDown({
        if ($_.Button -ne 'Left') { $form.Close(); return }
        $script:start = $_.Location
    })
    $form.Add_MouseMove({
        if ($null -ne $script:start) { Update-Box $_.Location; $form.Invalidate() }
    })
    $form.Add_Paint({ $_.Graphics.DrawRectangle([Drawing.Pens]::White, $script:box) })
    $form.Add_MouseUp({
        if ($null -ne $script:start -and $_.Button -eq 'Left') {
            Update-Box $_.Location
            $script:source = $form.PointToScreen($script:box.Location)
            $script:accepted = $true
        }
        $form.Close()
    })
    $form.Add_Shown({ $form.Activate() })
    [void]$form.ShowDialog()
    $r = $script:box
    if (!$script:accepted -or !$r.Width -or !$r.Height) { exit 1 }
    if ($r.Width -gt 8192 -or $r.Height -gt 8192 -or $r.Width * $r.Height -gt 8388608) { exit 3 }
    $form.Dispose()
    Start-Sleep -Milliseconds 100
    $image = [Drawing.Bitmap]::new($r.Width, $r.Height)
    $graphics = [Drawing.Graphics]::FromImage($image)
    $graphics.CopyFromScreen($source, [Drawing.Point]::Empty, $r.Size)
    $graphics.Dispose()
    try { Write-RegionPng $image } finally { $image.Dispose() }
    exit 0
} catch { exit 2 }
