@ECHO off
REM Fake Claude launcher (npm shim layout) for the ptyd conformance suites.
IF EXIST "%~dp0\node.exe" (
  "%~dp0\node.exe" "%~dp0\node_modules\@anthropic-ai\claude-code\cli.js" %*
) ELSE (
  node "%~dp0\node_modules\@anthropic-ai\claude-code\cli.js" %*
)
