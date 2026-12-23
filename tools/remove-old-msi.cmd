@echo off
rem Removes an old MSI install of FastFileSearch whose original .msi is gone (asks before changing anything).
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0remove-old-msi.ps1" -Pause %*
