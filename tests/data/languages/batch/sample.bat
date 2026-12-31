@echo off
rem Greets the user: comments, labels, variables and keywords.
REM An upper-case comment.
:: A double-colon comment.
setlocal enabledelayedexpansion
set NAME=world
set /a COUNT=1
if "%NAME%"=="world" (
    echo Hello %NAME% from %~dp0
) else (
    echo Bye !NAME! and %1
)
IF EXIST "%~dp0data.txt" GOTO done
for %%i in (*.txt) do echo %%i
if not defined NAME ECHO No name
COPY /Y a.txt b.txt
START notepad
myprog.exe --flag value
LS -la
call :greet "%NAME%"
goto :eof

:greet
echo Hi %~1
copy /y a.txt b.txt > nul
exit /b 0

:done
endlocal
