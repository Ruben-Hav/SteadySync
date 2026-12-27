# Starts the program when this user signs in, with the administrator rights that reading a whole drive needs.
param([string]$program)
$ErrorActionPreference = 'Stop'
$task = @{
    TaskName = 'SteadySync'
    Action   = New-ScheduledTaskAction -Execute $program
    Trigger  = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
    Settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0 -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    RunLevel = 'Highest'
}
Register-ScheduledTask @task -Force | Out-Null
