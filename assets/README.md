# App icon

The PNG is the runtime window icon and the multi-size ICO is the Windows
installer icon. The MSVC executable uses the same ICO through the compiled
resource, so icon support does not depend on the SDK resource compiler being on
PATH for every build.

After replacing the PNG and ICO, regenerate the checked-in resource with the
Windows SDK's resource compiler from this directory:

    rc.exe /nologo /fo uvc-lab.res uvc-lab.rc
