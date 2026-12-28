@echo off
rem Starts setup.ps1, whatever the PowerShell execution policy is.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup.ps1" %*
