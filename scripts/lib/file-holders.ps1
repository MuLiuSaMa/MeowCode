<#
列出占用指定文件的进程（Windows Restart Manager）。
用法：powershell -NoProfile -ExecutionPolicy Bypass -File scripts/lib/file-holders.ps1 -ListFile <paths.txt>
  paths.txt：UTF-8，每行一个绝对路径。
输出每行：<pid>\t<进程名>；没有占用者时输出为空，退出码 0。
#>
param([Parameter(Mandatory = $true)][string]$ListFile)

$ErrorActionPreference = 'Stop'

if (-not ('MeowCode.FileHolders' -as [type])) {
  Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

namespace MeowCode {
  public static class FileHolders {
    [StructLayout(LayoutKind.Sequential)]
    struct RM_UNIQUE_PROCESS {
      public int dwProcessId;
      public System.Runtime.InteropServices.ComTypes.FILETIME ProcessStartTime;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct RM_PROCESS_INFO {
      public RM_UNIQUE_PROCESS Process;
      [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string strAppName;
      [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string strServiceShortName;
      public int ApplicationType;
      public uint AppStatus;
      public uint TSSessionId;
      [MarshalAs(UnmanagedType.Bool)] public bool bRestartable;
    }

    [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
    static extern int RmStartSession(out uint pSessionHandle, int dwSessionFlags, string strSessionKey);
    [DllImport("rstrtmgr.dll")]
    static extern int RmEndSession(uint pSessionHandle);
    [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
    static extern int RmRegisterResources(uint pSessionHandle, uint nFiles, string[] rgsFilenames,
      uint nApplications, RM_UNIQUE_PROCESS[] rgApplications, uint nServices, string[] rgsServiceNames);
    [DllImport("rstrtmgr.dll")]
    static extern int RmGetList(uint dwSessionHandle, out uint pnProcInfoNeeded, ref uint pnProcInfo,
      [In, Out] RM_PROCESS_INFO[] rgAffectedApps, ref uint lpdwRebootReasons);

    public static List<string> Find(string[] files) {
      var result = new List<string>();
      uint session;
      string key = Guid.NewGuid().ToString();
      if (RmStartSession(out session, 0, key) != 0) return result;
      try {
        if (RmRegisterResources(session, (uint)files.Length, files, 0, null, 0, null) != 0) return result;
        uint needed = 0, count = 0, reasons = 0;
        int rc = RmGetList(session, out needed, ref count, null, ref reasons);
        if (rc != 234 || needed == 0) return result; // ERROR_MORE_DATA = 234
        var infos = new RM_PROCESS_INFO[needed];
        count = needed;
        if (RmGetList(session, out needed, ref count, infos, ref reasons) != 0) return result;
        for (int i = 0; i < count; i++) {
          result.Add(infos[i].Process.dwProcessId + "\t" + infos[i].strAppName);
        }
      } finally {
        RmEndSession(session);
      }
      return result;
    }
  }
}
'@
}

$existing = @(Get-Content -LiteralPath $ListFile | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) })
if ($existing.Count -eq 0) { exit 0 }

$seen = @{}
foreach ($entry in [MeowCode.FileHolders]::Find([string[]]$existing)) {
  if (-not $seen.ContainsKey($entry)) {
    $seen[$entry] = $true
    $entry
  }
}
exit 0
