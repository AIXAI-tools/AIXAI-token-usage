# 視窗畫面文字辨識共用腳本（winocr.rs 以 -EncodedCommand 執行，由 Rust 換入 __SECS__／__TITLES__／__PROCS__／__MATCH__）
# 只擷取符合標題與程序白名單的單一視窗（PrintWindow，不擷取整個螢幕），
# 圖片只在記憶體，辨識完立刻丟掉；只有 OCR 全文去空白後通過門檻才輸出文字行與位置（一行 JSON）。
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Runtime.WindowsRuntime
Add-Type @"
using System; using System.Text; using System.Runtime.InteropServices; using System.Collections.Generic;
public class AitOcr {
  public delegate bool EP(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EP f, IntPtr l);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out int p);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v);
  public struct RECT { public int L, T, R, B; }
  public static List<IntPtr> Find(string[] keys) {
    var r = new List<IntPtr>();
    EnumWindows((h, l) => {
      if (IsWindowVisible(h)) {
        var sb = new StringBuilder(512); GetWindowText(h, sb, 512);
        var t = sb.ToString();
        foreach (var k in keys) { if (t.IndexOf(k, StringComparison.OrdinalIgnoreCase) >= 0) { r.Add(h); break; } }
      }
      return true;
    }, IntPtr.Zero);
    return r;
  }
}
"@
# 每螢幕 DPI 感知 v2：取得實際像素大小，否則只截到左上角
[void][AitOcr]::SetProcessDpiAwarenessContext([IntPtr](-4))
$null = [Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType = WindowsRuntime]
$null = [Windows.Globalization.Language, Windows.Globalization, ContentType = WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder, Windows.Graphics, ContentType = WindowsRuntime]
$asTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
function Wait-Op($op, $type) { $t = $asTask.MakeGenericMethod($type).Invoke($null, @($op)); [void]$t.Wait(); $t.Result }

$eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage([Windows.Globalization.Language]::new('zh-Hant-TW'))
if ($null -eq $eng) { $eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages() }
if ($null -eq $eng) { [Console]::Out.WriteLine('{"error":"no_ocr"}'); exit 0 }

$titles = [string[]]@(__TITLES__)
$allowed = @(__PROCS__)
$groups = @(__MATCH__)
$deadline = (Get-Date).AddSeconds(__SECS__)
while ((Get-Date) -lt $deadline) {
  foreach ($h in [AitOcr]::Find($titles)) {
    if ([AitOcr]::IsIconic($h)) { continue }
    $procId = 0; [void][AitOcr]::GetWindowThreadProcessId($h, [ref]$procId)
    $name = (Get-Process -Id $procId -ErrorAction SilentlyContinue).ProcessName
    if ($allowed -notcontains "$name".ToLower()) { continue }
    $r = New-Object AitOcr+RECT; [void][AitOcr]::GetWindowRect($h, [ref]$r)
    $w = $r.R - $r.L; $hh = $r.B - $r.T
    if ($w -le 0 -or $hh -le 0 -or $w -gt 8000 -or $hh -gt 8000) { continue }
    $bmp = New-Object System.Drawing.Bitmap $w, $hh
    $ms = New-Object System.IO.MemoryStream
    try {
      $g = [System.Drawing.Graphics]::FromImage($bmp); $dc = $g.GetHdc()
      [void][AitOcr]::PrintWindow($h, $dc, 2)
      $g.ReleaseHdc($dc); $g.Dispose()
      $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); $ms.Position = 0
      $ras = [System.IO.WindowsRuntimeStreamExtensions]::AsRandomAccessStream($ms)
      $dec = Wait-Op ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($ras)) ([Windows.Graphics.Imaging.BitmapDecoder])
      $sb = Wait-Op ($dec.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
      $res = Wait-Op ($eng.RecognizeAsync($sb)) ([Windows.Media.Ocr.OcrResult])
      $sb.Dispose()
      $lines = @(foreach ($l in $res.Lines) { $b = @($l.Words)[0].BoundingRect; [pscustomobject]@{ t = $l.Text; y = [int]$b.Y; h = [int]$b.Height } })
      $full = ((($lines | ForEach-Object { $_.t }) -join '') -replace '\s+', '').ToLowerInvariant()
      $ok = $false
      foreach ($g in $groups) {
        $all = $true
        foreach ($k in $g.Split('|')) { if (-not $full.Contains($k)) { $all = $false; break } }
        if ($all) { $ok = $true; break }
      }
      if ($ok) {
        [Console]::Out.WriteLine((ConvertTo-Json -Compress -Depth 4 -InputObject @{ lines = $lines }))
        [Console]::Out.Flush()
      }
    } catch {
    } finally { $bmp.Dispose(); $ms.Dispose() }
  }
  Start-Sleep -Milliseconds 2000
}
