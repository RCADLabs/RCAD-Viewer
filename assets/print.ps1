# Prints one image, scaled to fit the page, after showing the Windows print dialog.
# Embedded in rcadview and run when the user chooses File > Print.
param([Parameter(Mandatory = $true)][string]$Path, [switch]$DryRun)

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$image = [System.Drawing.Image]::FromFile($Path)
try {
    $document = New-Object System.Drawing.Printing.PrintDocument
    $document.DocumentName = 'RCAD Viewer'
    $document.DefaultPageSettings.Landscape = $image.Width -gt $image.Height
    $document.add_PrintPage({
            param($sender, $e)
            $area = $e.MarginBounds
            $scale = [Math]::Min($area.Width / $image.Width, $area.Height / $image.Height)
            $width = $image.Width * $scale
            $height = $image.Height * $scale
            $e.Graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
            $e.Graphics.DrawImage($image,
                [single]($area.X + ($area.Width - $width) / 2),
                [single]($area.Y + ($area.Height - $height) / 2),
                [single]$width, [single]$height)
        })

    if ($DryRun) {
        # Lay the page out without sending anything to a printer.
        $document.PrintController = New-Object System.Drawing.Printing.PreviewPrintController
        $document.Print()
        'dry run ok'
    }
    else {
        $dialog = New-Object System.Windows.Forms.PrintDialog
        $dialog.Document = $document
        $dialog.UseEXDialog = $true
        if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
            $document.Print()
        }
    }
}
finally {
    $image.Dispose()
}