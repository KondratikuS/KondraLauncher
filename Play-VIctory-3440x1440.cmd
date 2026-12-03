@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem Launcher for a 21:9 monitor of 3440x1440 and a card with 16 GB of video
rem memory or more: Play-VIctory-16GB.cmd with the output size set.
rem   (no argument)  3440x1440. Not one of the title's own modes (all 16:9):
rem                  untested, the picture may be stretched or the title stop.
rem   safe           2560x1440, the title's own mode: bars left and right.
rem The window is fitted to the screen's work area: with the taskbar showing
rem it is a little smaller than the output and the picture is scaled to it.
rem Set the taskbar to hide itself for 1:1 pixels.
rem Opt-in (set before calling):
rem   set VICTORY_RENDER_SCALE=1.0   (render at the output size, not 2/3 of it)
if /i "%~1"=="safe" (
  if not defined VICTORY_OUTPUT set "VICTORY_OUTPUT=2560x1440"
) else if "%~1"=="" (
  if not defined VICTORY_OUTPUT set "VICTORY_OUTPUT=3440x1440"
) else (
  echo Usage: Play-VIctory-3440x1440.cmd [safe] 1>&2
  exit /b 2
)
echo VIctory output: %VICTORY_OUTPUT%
call "%~dp0Play-VIctory-16GB.cmd"
exit /b %errorlevel%
