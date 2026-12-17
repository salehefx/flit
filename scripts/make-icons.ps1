# Generates Flit's original logo icons (PNG sizes + multi-size Windows ICO) into assets\logo,
# and updates the browser extension icons from the same artwork.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\make-icons.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root 'assets\logo'
New-Item -ItemType Directory -Path $out -Force | Out-Null

Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;

public static class FlitLogo
{
    private static GraphicsPath RoundedRect(RectangleF r, float radius)
    {
        GraphicsPath path = new GraphicsPath();
        float d = radius * 2f;
        path.AddArc(r.X, r.Y, d, d, 180f, 90f);
        path.AddArc(r.Right - d, r.Y, d, d, 270f, 90f);
        path.AddArc(r.Right - d, r.Bottom - d, d, d, 0f, 90f);
        path.AddArc(r.X, r.Bottom - d, d, d, 90f, 90f);
        path.CloseFigure();
        return path;
    }

    private static void DrawMark(Graphics g, float scale)
    {
        // Rounded blue tile with a subtle three-stop gradient.
        RectangleF tile = new RectangleF(8f * scale, 8f * scale, 240f * scale, 240f * scale);
        using (GraphicsPath shape = RoundedRect(tile, 56f * scale))
        {
            using (LinearGradientBrush bg = new LinearGradientBrush(
                new PointF(tile.Left, tile.Top),
                new PointF(tile.Right, tile.Bottom),
                Color.FromArgb(255, 96, 165, 250),
                Color.FromArgb(255, 29, 78, 216)))
            {
                ColorBlend blend = new ColorBlend();
                blend.Colors = new Color[] {
                    Color.FromArgb(255, 96, 165, 250),
                    Color.FromArgb(255, 37, 99, 235),
                    Color.FromArgb(255, 29, 78, 216)
                };
                blend.Positions = new float[] { 0f, 0.5f, 1f };
                bg.InterpolationColors = blend;
                g.FillPath(bg, shape);
            }
            // Soft top gloss.
            using (LinearGradientBrush gloss = new LinearGradientBrush(
                new RectangleF(tile.Left, tile.Top, tile.Width, tile.Height * 0.5f),
                Color.FromArgb(36, 255, 255, 255),
                Color.FromArgb(0, 255, 255, 255),
                90f))
            {
                GraphicsPath clip = RoundedRect(tile, 56f * scale);
                g.SetClip(clip);
                g.FillRectangle(gloss, tile.Left, tile.Top, tile.Width, tile.Height * 0.5f);
                g.ResetClip();
                clip.Dispose();
            }
            using (Pen border = new Pen(Color.FromArgb(46, 255, 255, 255), 2.5f * scale))
            {
                border.LineJoin = LineJoin.Round;
                g.DrawPath(border, shape);
            }
        }

        Color white = Color.White;
        // Two speed lines on the left.
        using (Pen p = new Pen(white, 18f * scale))
        {
            p.StartCap = LineCap.Round;
            p.EndCap = LineCap.Round;
            g.DrawLine(p, 50f * scale, 82f * scale, 99f * scale, 82f * scale);
            g.DrawLine(p, 63f * scale, 110f * scale, 99f * scale, 110f * scale);
        }
        // Shaft of the downward arrow.
        using (Pen p = new Pen(white, 26f * scale))
        {
            p.StartCap = LineCap.Round;
            p.EndCap = LineCap.Round;
            g.DrawLine(p, 148f * scale, 53f * scale, 148f * scale, 132f * scale);
        }
        // Rounded arrow head.
        PointF[] tri = new PointF[] {
            new PointF(100f * scale, 130f * scale),
            new PointF(196f * scale, 130f * scale),
            new PointF(148f * scale, 201f * scale)
        };
        using (Pen p = new Pen(white, 18f * scale))
        {
            p.LineJoin = LineJoin.Round;
            g.DrawPolygon(p, tri);
        }
        using (SolidBrush b = new SolidBrush(white))
        {
            g.FillPolygon(b, tri);
        }
    }

    public static void Render(string pngPath, int size)
    {
        const int super = 1024;
        float scale = super / 256f;
        using (Bitmap high = new Bitmap(super, super, PixelFormat.Format32bppArgb))
        {
            using (Graphics g = Graphics.FromImage(high))
            {
                g.SmoothingMode = SmoothingMode.AntiAlias;
                g.PixelOffsetMode = PixelOffsetMode.HighQuality;
                g.CompositingQuality = CompositingQuality.HighQuality;
                g.Clear(Color.Transparent);
                DrawMark(g, scale);
            }
            using (Bitmap output = new Bitmap(size, size, PixelFormat.Format32bppArgb))
            {
                output.SetResolution(96f, 96f);
                using (Graphics og = Graphics.FromImage(output))
                {
                    og.InterpolationMode = InterpolationMode.HighQualityBicubic;
                    og.SmoothingMode = SmoothingMode.AntiAlias;
                    og.PixelOffsetMode = PixelOffsetMode.HighQuality;
                    og.CompositingQuality = CompositingQuality.HighQuality;
                    og.Clear(Color.Transparent);
                    using (ImageAttributes ia = new ImageAttributes())
                    {
                        ia.SetWrapMode(WrapMode.TileFlipXY);
                        og.DrawImage(high, new Rectangle(0, 0, size, size), 0, 0, super, super, GraphicsUnit.Pixel, ia);
                    }
                }
                output.Save(pngPath, ImageFormat.Png);
            }
        }
    }
}
'@

$sizes = @(16, 24, 32, 48, 64, 128, 256)
$pngPaths = @{}
foreach ($size in $sizes) {
    $path = Join-Path $out ("icon-{0}.png" -f $size)
    [FlitLogo]::Render($path, $size)
    $pngPaths[$size] = $path
}

# Build a PNG-compressed multi-resolution ICO (supported by Windows Vista+ and Inno Setup).
$icoPath = Join-Path $out 'flit.ico'
$scripts = @()
foreach ($size in $sizes) {
    $bytes = [System.IO.File]::ReadAllBytes($pngPaths[$size])
    $scripts += ,@($size, $bytes)
}
$offset = 6 + (16 * $sizes.Count)
$stream = [System.IO.File]::Create($icoPath)
$writer = New-Object System.IO.BinaryWriter($stream)
$writer.Write([UInt16]0)
$writer.Write([UInt16]1)
$writer.Write([UInt16]$sizes.Count)
foreach ($entry in $scripts) {
    $size = [int]$entry[0]
    $bytes = [byte[]]$entry[1]
    if ($size -ge 256) { $dim = [byte]0 } else { $dim = [byte]$size }
    $writer.Write($dim)
    $writer.Write($dim)
    $writer.Write([byte]0)
    $writer.Write([byte]0)
    $writer.Write([UInt16]1)
    $writer.Write([UInt16]32)
    $writer.Write([UInt32]$bytes.Length)
    $writer.Write([UInt32]$offset)
    $offset += $bytes.Length
}
foreach ($entry in $scripts) {
    $writer.Write([byte[]]$entry[1])
}
$writer.Flush()
$writer.Close()
$stream.Dispose()

# Keep the browser extension icons in sync with the app icon.
$extIcons = Join-Path $root 'extension\icons'
New-Item -ItemType Directory -Path $extIcons -Force | Out-Null
Copy-Item $pngPaths[16] (Join-Path $extIcons 'icon16.png') -Force
Copy-Item $pngPaths[32] (Join-Path $extIcons 'icon32.png') -Force
Copy-Item $pngPaths[48] (Join-Path $extIcons 'icon48.png') -Force
Copy-Item $pngPaths[128] (Join-Path $extIcons 'icon128.png') -Force

Write-Host "Generated icons in $out"
Get-ChildItem $out | Select-Object Name, Length | Format-Table -AutoSize
