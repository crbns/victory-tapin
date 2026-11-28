@echo off
rem Starts your own copy of the title with this fork's low-memory settings (scripts\play-tapin.ps1).
rem   PLAY-TAPIN.cmd                                   asks for your game_scarlett_master.exe once and remembers it
rem   PLAY-TAPIN.cmd "D:\MyDump\game_scarlett_master.exe" [more play-tapin.ps1 options, e.g. -Fps 30 -NoRebar]
rem The path you give is kept in play-tapin-exe.txt next to this file (git-ignored); delete it to be asked again.
rem A game_scarlett_master.exe in this folder is found by itself. Extra switches: scripts\play-tapin.ps1 -More.
setlocal
set "HERE=%~dp0"
set "EXEFILE=%HERE%play-tapin-exe.txt"
set "GAMEEXE="
if not "%~1"=="" (
    set "GAMEEXE=%~1"
    shift
) else (
    if exist "%EXEFILE%" set /p GAMEEXE=<"%EXEFILE%"
)
if not defined GAMEEXE if exist "%HERE%game_scarlett_master.exe" set "GAMEEXE=%HERE%game_scarlett_master.exe"
if not defined GAMEEXE (
    echo Path of YOUR OWN dump's game_scarlett_master.exe ^(no game files come with this repository^):
    set /p GAMEEXE=^>
)
set "GAMEEXE=%GAMEEXE:"=%"
if not exist "%GAMEEXE%" (
    echo No file "%GAMEEXE%".
    if exist "%EXEFILE%" del "%EXEFILE%"
    pause
    exit /b 1
)
> "%EXEFILE%" echo %GAMEEXE%
set "REST="
:collect
if "%~1"=="" goto run
set REST=%REST% %1
shift
goto collect
:run
powershell -NoProfile -ExecutionPolicy Bypass -File "%HERE%scripts\play-tapin.ps1" -Exe "%GAMEEXE%" %REST%
if errorlevel 1 pause
endlocal
