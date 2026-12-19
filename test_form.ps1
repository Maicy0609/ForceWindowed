Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$f = New-Object System.Windows.Forms.Form
$f.FormBorderStyle = 'None'
$f.StartPosition = 'Manual'
$f.Bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$f.BackColor = [System.Drawing.Color]::FromArgb(20, 60, 90)
$f.Text = 'fw-test-fullscreen'
$l = New-Object System.Windows.Forms.Label
$l.Text = 'fullscreen borderless test window'
$l.ForeColor = [System.Drawing.Color]::White
$l.AutoSize = $true
$l.Location = New-Object System.Drawing.Point(80, 80)
$f.Controls.Add($l)
[System.Windows.Forms.Application]::Run($f)
