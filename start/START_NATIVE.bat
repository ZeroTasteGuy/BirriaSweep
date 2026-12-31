@echo off
rem BirriaSweep with the native bridge: 80 MS/s, the stick steps through the sweep by itself.
rem Needs birria-bridge.exe next to this file, the driver build in lib\ and the page in ui\.
rem Stop it with Ctrl+C. Never end it in the Task Manager: the stick then has to be replugged.
cd /d "%~dp0"
birria-bridge.exe --lib lib --ui ui --rate 80 %*
pause
