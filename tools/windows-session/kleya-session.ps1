# Run only through Kleya's verified WSL bridge. One exact, application-owned entry.
$ErrorActionPreference = 'Stop'
try {
    $request = [Console]::ReadLine() | ConvertFrom-Json
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    if ($request.sid -cne $sid) { exit 2 }
    if ($request.preset -cnotmatch '\A(agent|github|azure|cloudflare|gcp|aws)\z') { exit 2 }
    if ($request.selector -cnotmatch '\A[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}\z') { exit 2 }
    $target = "Kleya/session/$($request.preset)/$($request.selector)"
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class KleyaSession {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct Entry {
        public UInt32 flags, type;
        public string target, comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME lastWritten;
        public UInt32 length;
        public IntPtr data;
    }
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, ExactSpelling=true, SetLastError=true)]
    static extern bool CredReadW(string target, uint type, uint flags, out IntPtr result);
    [DllImport("advapi32.dll")]
    static extern void CredFree(IntPtr entry);
    public static string Read(string target) {
        IntPtr ptr;
        if (!CredReadW(target,1,0,out ptr)) {
            int error=Marshal.GetLastWin32Error();
            if (error==1223) return "cancel";
            if (error==1168 || error==5 || error==1312) return "denied";
            throw new InvalidOperationException();
        }
        try {
            Entry entry=(Entry)Marshal.PtrToStructure(ptr,typeof(Entry));
            if (entry.type!=1 || entry.target!=target || entry.length==0 || entry.length>2560) return "denied";
            byte[] bytes=new byte[entry.length];
            Marshal.Copy(entry.data,bytes,0,bytes.Length);
            return Convert.ToBase64String(bytes);
        } finally { CredFree(ptr); }
    }
}
'@
    [Console]::WriteLine([KleyaSession]::Read($target))
} catch { exit 74 }
