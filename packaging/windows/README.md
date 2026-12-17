# Build the Windows installer

Requires Windows x64 with the Rust MSVC toolchain, NSIS, and 7-Zip. Run:

    .\packaging\windows\build-core.ps1
    .\packaging\windows\package.ps1

The scripts build a static-CRT release, package it with the notices, extract the setup archive, and compare the payload hashes byte for byte. Outputs: target\UVC-Lab-setup.exe and target\UVC-Lab-setup.exe.sha256.

The installer installs under %LOCALAPPDATA%\Programs\UVC Lab for the current user. Uninstall removes the program files and shortcuts, not the UVC Lab workspace. It does not install camera drivers or additional runtimes.
