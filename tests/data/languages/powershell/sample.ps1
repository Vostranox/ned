<# A sample for the powershell pack. #>
function Get-Greeting {
    param([string]$Name = "world")
    $items = @{ Count = 2; Kind = 'demo' }
    if ($Name -ne "") { return "Hello, $Name" }
}
Write-Host (Get-Greeting -Name "ned")
