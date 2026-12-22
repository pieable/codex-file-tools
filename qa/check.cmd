@echo off
setlocal DisableDelayedExpansion
set "folder=bin"
if "%1"=="" goto arguments_done
if /i not "%~1"=="-Built" goto usage
if not "%2"=="" goto usage
set "folder=target\release"
:arguments_done
for %%I in ("%~dp0..") do set "root=%%~fI"
set "program=%root%\%folder%\codex-files.exe"
if not exist "%program%" goto missing_program
if exist "%program%\NUL" goto missing_program

set "python="
set "candidate=%USERPROFILE%\.cache\codex-runtimes\codex-primary-runtime\dependencies\python\python.exe"
call :try_python
if defined python goto python_ready
set "search_path=%PATH:"=%"
for %%D in ("%search_path:;=" "%") do (
    if not "%%~D"=="" (
        set "candidate=%%~D\python.exe"
        call :try_python
        if defined python goto python_ready
        set "candidate=%%~D\python3.exe"
        call :try_python
        if defined python goto python_ready
    )
)
>&2 echo Python 3.11+ required.
exit /b 2

:python_ready
rem Use a private temporary directory for suite output, outside the source tree.
if not defined TEMP goto no_temp
set "scratch=%TEMP%\files-check-%RANDOM%-%RANDOM%"
if exist "%scratch%" goto make_scratch
goto create_scratch
:make_scratch
set "scratch=%TEMP%\files-check-%RANDOM%-%RANDOM%"
if exist "%scratch%" goto make_scratch
:create_scratch
mkdir "%scratch%" 2>nul
if errorlevel 1 goto scratch_failed
for %%S in (accept composition metadata query find grep git_read) do (
    set "suite=%%S"
    call :run_suite || goto suite_failed
)
rd "%scratch%" 2>nul
echo PASS: accept, composition, metadata, query, find, grep, git_read (%folder%\codex-files.exe)
exit /b 0

:try_python
if not exist "%candidate%" exit /b 0
if exist "%candidate%\NUL" exit /b 0
"%candidate%" -I -S -B -c "import sys; sys.exit(0 if sys.version_info.major == 3 and sys.version_info.minor >= 11 else 1)" >nul 2>&1
if not "%errorlevel%"=="0" exit /b 0
set "python=%candidate%"
exit /b 0

:run_suite
"%python%" -I -S -B -X utf8 "%~dp0%suite%.py" "%program%" >"%scratch%\report.txt" 2>&1
set "suite_code=%errorlevel%"
if not "%suite_code%"=="0" goto report_failure
del /q "%scratch%\report.txt" 2>nul
exit /b 0
:report_failure
>&2 echo FAIL: %suite% (exit %suite_code%)
type "%scratch%\report.txt" 1>&2
del /q "%scratch%\report.txt" 2>nul
rd "%scratch%" 2>nul
exit /b %suite_code%
:suite_failed
exit /b %suite_code%

:missing_program
>&2 echo Missing executable: "%program%"
exit /b 2
:scratch_failed
>&2 echo Cannot create temporary directory: "%scratch%"
exit /b 2
:no_temp
>&2 echo TEMP is not configured.
exit /b 2
:usage
>&2 echo Usage: check.cmd [-Built]
exit /b 2
