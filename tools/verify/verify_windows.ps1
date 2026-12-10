# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

<#
.SYNOPSIS
Checks the Windows security assumptions (A2, A3, A15, A20, A21, A22, A24,
A26) on this machine.

.DESCRIPTION
Run it from an elevated Windows PowerShell 5.1 on a test machine. It prints one line per check
("A3    PASS  details") and writes the same lines to verify_report_<host>_<date>.txt next to this
script. Send that file back.

It does not touch the Alyvix installation. Everything it creates has the AlyvixVerify prefix and
is removed at the end, also when a check fails or the script is stopped with Ctrl+C:
- the folder %ProgramData%\AlyvixVerify (helper programs, test folders and files);
- the local user AlyvixVerifyUser (logged on once through RDP, then logged off and deleted);
- the service AlyvixVerifySystem, which runs as LocalSystem like the Alyvix Orchestrator;
- the service AlyvixVerifyWeb, which runs as the virtual account NT SERVICE\AlyvixVerifyWeb,
  not an administrator, with only SeChangeNotifyPrivilege, like the Alyvix Web Server.
It also removes what the previous version of this script may have left behind (service
AlyvixVerify, its entry in Administrators, the saved audit policy).

.PARAMETER AlyvixServer
Path of alyvix-server.exe, used to log the test user on (--client-rdp). Default: the build in
target\release of this repository.

.PARAMETER PythonHome
Python folder of the agent (A15, A20). Default: system.python_home of %ProgramData%\Alyvix\config.json.
#>
[CmdletBinding()]
param(
    [string]$AlyvixServer,
    [string]$PythonHome
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'

$Prefix = 'AlyvixVerify'
$SystemService = 'AlyvixVerifySystem'
$WebService = 'AlyvixVerifyWeb'
$OldService = 'AlyvixVerify'
$WorkDir = Join-Path $env:ProgramData $Prefix
$BinDir = Join-Path $WorkDir 'bin'
$OutDir = Join-Path $WorkDir 'out'
$WebDir = Join-Path $WorkDir 'web'
$ConfigDir = Join-Path $WorkDir 'config'
$TenantDir = Join-Path $WorkDir 'tenant'
$SecretsDir = Join-Path $WorkDir 'secrets'
$TestUser = 'AlyvixVerifyUser'
$OldTaskName = 'AlyvixVerifyTask'
$OldRegistryKey = 'HKLM:\Software\AlyvixVerify'
$AuditBackup = Join-Path $WorkDir 'auditpol_backup.csv'
$FullPrivilegeBackup = Join-Path $WorkDir 'full_privilege_auditing.txt'
$LsaKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Lsa'
$AdministratorsSid = 'S-1-5-32-544'
$SystemSid = 'S-1-5-18'
$RemoteDesktopUsersSid = 'S-1-5-32-555'
$DpapiEntropy = 'AlyvixVerify DPAPI test'

$Results = New-Object System.Collections.Generic.List[string]
$Stamp = Get-Date -Format 'yyyyMMdd-HHmm'
$ReportFile = Join-Path $PSScriptRoot "verify_report_$($env:COMPUTERNAME)_$Stamp.txt"

function Write-Result([string]$Check, [string]$Status, [string]$Details) {
    $line = '{0,-5} {1,-5} {2}' -f $Check, $Status, $Details
    $Results.Add($line)
    Write-Host $line
}

# Win32 calls that PowerShell has no cmdlet for. Compiled to a DLL too, so that the LocalSystem
# probe can load it without compiling anything.
$NativeSource = @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;

namespace AlyvixVerify
{
    public class SessionRow { public int Id; public int State; public string User; }
    public class ProcessRow { public int SessionId; public int Pid; public string Name; }

    // What the orchestrator learns about the process at the other end of a socket.
    public class PeerInfo
    {
        public int Pid;
        public string Sid = "";
        public string Account = "";
        public string Image = "";
        public string Started = "";
        public bool AdminEnabled;
        public string Error = "";
    }

    public static class Native
    {
        [StructLayout(LayoutKind.Sequential)]
        struct WTS_SESSION_INFO { public int SessionId; public IntPtr WinStationName; public int State; }

        [StructLayout(LayoutKind.Sequential)]
        struct WTS_PROCESS_INFO { public int SessionId; public int ProcessId; public IntPtr ProcessName; public IntPtr UserSid; }

        [StructLayout(LayoutKind.Sequential)]
        struct MIB_TCPROW_OWNER_PID { public uint State; public uint LocalAddr; public uint LocalPort; public uint RemoteAddr; public uint RemotePort; public uint OwningPid; }

        [StructLayout(LayoutKind.Sequential)]
        struct LOCALGROUP_MEMBERS_INFO_0 { public IntPtr Sid; }

        [StructLayout(LayoutKind.Sequential)]
        struct SERVICE_SID_INFO { public int SidType; }

        [StructLayout(LayoutKind.Sequential)]
        struct SERVICE_REQUIRED_PRIVILEGES_INFO { public IntPtr Privileges; }

        [DllImport("wtsapi32.dll", SetLastError = true)]
        static extern bool WTSEnumerateSessionsW(IntPtr server, int reserved, int version, out IntPtr info, out int count);
        [DllImport("wtsapi32.dll", SetLastError = true)]
        static extern bool WTSQuerySessionInformationW(IntPtr server, int sessionId, int infoClass, out IntPtr buffer, out int bytes);
        [DllImport("wtsapi32.dll", SetLastError = true)]
        static extern bool WTSEnumerateProcessesW(IntPtr server, int reserved, int version, out IntPtr info, out int count);
        [DllImport("wtsapi32.dll")]
        static extern void WTSFreeMemory(IntPtr memory);
        [DllImport("wtsapi32.dll", SetLastError = true)]
        static extern bool WTSLogoffSession(IntPtr server, int sessionId, bool wait);

        [DllImport("iphlpapi.dll")]
        static extern uint GetExtendedTcpTable(IntPtr table, ref int size, bool order, int family, int tableClass, uint reserved);

        [DllImport("kernel32.dll", SetLastError = true)]
        static extern IntPtr OpenProcess(int access, bool inherit, int pid);
        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern bool QueryFullProcessImageNameW(IntPtr process, int flags, StringBuilder name, ref int size);
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool GetProcessTimes(IntPtr process, out long creation, out long exit, out long kernel, out long user);
        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool OpenProcessToken(IntPtr process, int access, out IntPtr token);
        [DllImport("kernel32.dll")]
        static extern bool CloseHandle(IntPtr handle);

        [DllImport("netapi32.dll", CharSet = CharSet.Unicode)]
        static extern int NetLocalGroupDelMembers(string server, string group, int level, ref LOCALGROUP_MEMBERS_INFO_0 members, int count);

        [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern IntPtr OpenSCManagerW(string machine, string database, int access);
        [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern IntPtr CreateServiceW(IntPtr scm, string name, string display, int access, int type, int start,
            int errorControl, string path, string group, IntPtr tag, string dependencies, string account, string password);
        [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern IntPtr OpenServiceW(IntPtr scm, string name, int access);
        [DllImport("advapi32.dll", SetLastError = true, EntryPoint = "ChangeServiceConfig2W")]
        static extern bool ChangeServiceSidInfo(IntPtr service, int level, ref SERVICE_SID_INFO info);
        [DllImport("advapi32.dll", SetLastError = true, EntryPoint = "ChangeServiceConfig2W")]
        static extern bool ChangeServicePrivileges(IntPtr service, int level, ref SERVICE_REQUIRED_PRIVILEGES_INFO info);
        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool DeleteService(IntPtr service);
        [DllImport("advapi32.dll")]
        static extern bool CloseServiceHandle(IntPtr handle);

        const int WTSUserName = 5;
        const int WTSDomainName = 7;
        const int AF_INET = 2;
        const int TCP_TABLE_OWNER_PID_CONNECTIONS = 4;
        const uint ERROR_INSUFFICIENT_BUFFER = 122;
        const int PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
        const int TOKEN_DUPLICATE = 0x2;
        const int TOKEN_QUERY = 0x8;
        const int ERROR_MEMBER_NOT_IN_ALIAS = 1377;
        const int ERROR_SERVICE_DOES_NOT_EXIST = 1060;
        const int SC_MANAGER_ALL_ACCESS = 0xF003F;
        const int SERVICE_ALL_ACCESS = 0xF01FF;
        const int DELETE = 0x10000;

        public static List<SessionRow> Sessions()
        {
            IntPtr info;
            int count;
            if (!WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out info, out count)) throw new Win32Exception();
            var rows = new List<SessionRow>();
            try
            {
                int size = Marshal.SizeOf(typeof(WTS_SESSION_INFO));
                for (int i = 0; i < count; i++)
                {
                    var row = (WTS_SESSION_INFO)Marshal.PtrToStructure(new IntPtr(info.ToInt64() + (long)i * size), typeof(WTS_SESSION_INFO));
                    rows.Add(new SessionRow { Id = row.SessionId, State = row.State, User = Account(row.SessionId) });
                }
            }
            finally { WTSFreeMemory(info); }
            return rows;
        }

        static string QueryString(int sessionId, int infoClass)
        {
            IntPtr buffer;
            int bytes;
            if (!WTSQuerySessionInformationW(IntPtr.Zero, sessionId, infoClass, out buffer, out bytes)) return "";
            try { return Marshal.PtrToStringUni(buffer) ?? ""; }
            finally { WTSFreeMemory(buffer); }
        }

        static string Account(int sessionId)
        {
            string user = QueryString(sessionId, WTSUserName);
            if (user.Length == 0) return "";
            string domain = QueryString(sessionId, WTSDomainName);
            return domain.Length == 0 ? user : domain + "\\" + user;
        }

        // Every process with its session id; the owner comes from Describe.
        public static List<ProcessRow> Processes()
        {
            IntPtr info;
            int count;
            if (!WTSEnumerateProcessesW(IntPtr.Zero, 0, 1, out info, out count)) throw new Win32Exception();
            var rows = new List<ProcessRow>();
            try
            {
                int size = Marshal.SizeOf(typeof(WTS_PROCESS_INFO));
                for (int i = 0; i < count; i++)
                {
                    var row = (WTS_PROCESS_INFO)Marshal.PtrToStructure(new IntPtr(info.ToInt64() + (long)i * size), typeof(WTS_PROCESS_INFO));
                    rows.Add(new ProcessRow { SessionId = row.SessionId, Pid = row.ProcessId, Name = Marshal.PtrToStringUni(row.ProcessName) });
                }
            }
            finally { WTSFreeMemory(info); }
            return rows;
        }

        static int Port(uint raw) { return (int)(((raw & 0xFF) << 8) | ((raw >> 8) & 0xFF)); }

        // PID of the IPv4 TCP connection with these ports, or -1.
        public static int OwnerPid(int localPort, int remotePort)
        {
            int size = 0;
            GetExtendedTcpTable(IntPtr.Zero, ref size, false, AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS, 0);
            for (int attempt = 0; attempt < 5; attempt++)
            {
                IntPtr buffer = Marshal.AllocHGlobal(size);
                try
                {
                    uint status = GetExtendedTcpTable(buffer, ref size, false, AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS, 0);
                    if (status == ERROR_INSUFFICIENT_BUFFER) continue;
                    if (status != 0) throw new Win32Exception((int)status);
                    int count = Marshal.ReadInt32(buffer);
                    int rowSize = Marshal.SizeOf(typeof(MIB_TCPROW_OWNER_PID));
                    for (int i = 0; i < count; i++)
                    {
                        var row = (MIB_TCPROW_OWNER_PID)Marshal.PtrToStructure(new IntPtr(buffer.ToInt64() + 4 + (long)i * rowSize), typeof(MIB_TCPROW_OWNER_PID));
                        if (Port(row.LocalPort) == localPort && Port(row.RemotePort) == remotePort) return (int)row.OwningPid;
                    }
                    return -1;
                }
                finally { Marshal.FreeHGlobal(buffer); }
            }
            return -1;
        }

        public static PeerInfo Describe(int pid)
        {
            var info = new PeerInfo { Pid = pid };
            IntPtr process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid);
            if (process == IntPtr.Zero) { info.Error = "OpenProcess error " + Marshal.GetLastWin32Error(); return info; }
            try
            {
                var name = new StringBuilder(1024);
                int size = name.Capacity;
                if (QueryFullProcessImageNameW(process, 0, name, ref size)) info.Image = name.ToString();
                else info.Error += "QueryFullProcessImageNameW error " + Marshal.GetLastWin32Error() + "; ";
                long creation, exit, kernel, user;
                if (GetProcessTimes(process, out creation, out exit, out kernel, out user)) info.Started = DateTime.FromFileTimeUtc(creation).ToString("o");
                else info.Error += "GetProcessTimes error " + Marshal.GetLastWin32Error() + "; ";
                IntPtr token;
                if (!OpenProcessToken(process, TOKEN_QUERY | TOKEN_DUPLICATE, out token))
                {
                    info.Error += "OpenProcessToken error " + Marshal.GetLastWin32Error();
                    return info;
                }
                try
                {
                    using (var identity = new WindowsIdentity(token))
                    {
                        info.Sid = identity.User.Value;
                        try { info.Account = identity.User.Translate(typeof(NTAccount)).Value; } catch (IdentityNotMappedException) { }
                        // Enabled membership only: a filtered (non-elevated) token has it as deny-only.
                        info.AdminEnabled = new WindowsPrincipal(identity).IsInRole(new SecurityIdentifier("S-1-5-32-544"));
                    }
                }
                catch (Exception e) { info.Error += e.GetType().Name + ": " + e.Message; }
                finally { CloseHandle(token); }
            }
            finally { CloseHandle(process); }
            return info;
        }

        public static void Logoff(int sessionId)
        {
            if (!WTSLogoffSession(IntPtr.Zero, sessionId, false)) throw new Win32Exception();
        }

        // Leftover of the previous version of this script, which put its account in Administrators.
        public static void RemoveFromLocalGroup(string group, string sidString)
        {
            var sid = new SecurityIdentifier(sidString);
            var bytes = new byte[sid.BinaryLength];
            sid.GetBinaryForm(bytes, 0);
            var handle = GCHandle.Alloc(bytes, GCHandleType.Pinned);
            try
            {
                var member = new LOCALGROUP_MEMBERS_INFO_0 { Sid = handle.AddrOfPinnedObject() };
                int status = NetLocalGroupDelMembers(null, group, 0, ref member, 1);
                if (status != 0 && status != ERROR_MEMBER_NOT_IN_ALIAS) throw new Win32Exception(status);
            }
            finally { handle.Free(); }
        }

        // Own-process service. account null means LocalSystem; privileges null keeps the account's own.
        public static void CreateService(string name, string path, string account, string[] privileges)
        {
            IntPtr scm = OpenSCManagerW(null, null, SC_MANAGER_ALL_ACCESS);
            if (scm == IntPtr.Zero) throw new Win32Exception();
            IntPtr multiString = IntPtr.Zero;
            try
            {
                // PowerShell passes $null as "", which Windows refuses as an account name.
                if (account == "") account = null;
                IntPtr service = CreateServiceW(scm, name, name, SERVICE_ALL_ACCESS, 0x10, 3, 1, path, null, IntPtr.Zero, null, account, null);
                if (service == IntPtr.Zero) throw new Win32Exception();
                try
                {
                    var sidInfo = new SERVICE_SID_INFO { SidType = 1 };
                    if (!ChangeServiceSidInfo(service, 5, ref sidInfo)) throw new Win32Exception();
                    if (privileges != null)
                    {
                        multiString = Marshal.StringToHGlobalUni(string.Join("\0", privileges) + "\0");
                        var privilegeInfo = new SERVICE_REQUIRED_PRIVILEGES_INFO { Privileges = multiString };
                        if (!ChangeServicePrivileges(service, 6, ref privilegeInfo)) throw new Win32Exception();
                    }
                }
                finally { CloseServiceHandle(service); }
            }
            finally
            {
                if (multiString != IntPtr.Zero) Marshal.FreeHGlobal(multiString);
                CloseServiceHandle(scm);
            }
        }

        public static void DeleteServiceIfPresent(string name)
        {
            IntPtr scm = OpenSCManagerW(null, null, SC_MANAGER_ALL_ACCESS);
            if (scm == IntPtr.Zero) throw new Win32Exception();
            try
            {
                IntPtr service = OpenServiceW(scm, name, DELETE);
                if (service == IntPtr.Zero)
                {
                    int error = Marshal.GetLastWin32Error();
                    if (error == ERROR_SERVICE_DOES_NOT_EXIST) return;
                    throw new Win32Exception(error);
                }
                try { if (!DeleteService(service)) throw new Win32Exception(); }
                finally { CloseServiceHandle(service); }
            }
            finally { CloseServiceHandle(scm); }
        }
    }
}
'@

# A real (minimal) service: it starts the probe named on its command line as a child process,
# which gets a copy of the service token, and then just waits to be stopped.
$HostSource = @'
using System;
using System.Diagnostics;
using System.IO;
using System.ServiceProcess;

public class AlyvixVerifyHost : ServiceBase
{
    public AlyvixVerifyHost() { ServiceName = "AlyvixVerify"; CanStop = true; }

    public static void Main() { ServiceBase.Run(new AlyvixVerifyHost()); }

    protected override void OnStart(string[] args)
    {
        string[] commandLine = Environment.GetCommandLineArgs();
        string folder = Path.GetDirectoryName(typeof(AlyvixVerifyHost).Assembly.Location);
        string script = Path.Combine(folder, commandLine.Length > 1 ? commandLine[1] : "probe.ps1");
        string powershell = Path.Combine(Environment.SystemDirectory, @"WindowsPowerShell\v1.0\powershell.exe");
        string arguments = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"" + script + "\"";
        Process.Start(new ProcessStartInfo(powershell, arguments) { UseShellExecute = false, CreateNoWindow = true });
    }
}
'@

# Shared head of both probes: parameters, result file, error handling.
$ProbeHead = @'
$ErrorActionPreference = 'Stop'
$BinDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$params = Get-Content -Path (Join-Path $BinDir 'probe_params.json') -Raw | ConvertFrom-Json

function Write-Result([string]$Check, [string]$Status, [string]$Details) {
    Add-Content -Path $ResultFile -Encoding Ascii -Value ('{0,-5} {1,-5} {2}' -f $Check, $Status, $Details)
}

function Invoke-Check([string]$Check, [scriptblock]$Body) {
    try { & $Body } catch { Write-Result $Check 'FAIL' ("{0}: {1}" -f $_.Exception.GetType().Name, $_.Exception.Message) }
}
'@

# The Alyvix Orchestrator stand-in: LocalSystem. Results in out\probe_results.txt.
$SystemProbeSource = $ProbeHead + @'
$ResultFile = Join-Path $params.OutDir 'probe_results.txt'

function Get-Peer([Net.Sockets.TcpClient]$Client, [int]$ListenPort) {
    $remotePort = ([Net.IPEndPoint]$Client.Client.RemoteEndPoint).Port
    $ownerPid = [AlyvixVerify.Native]::OwnerPid($remotePort, $ListenPort)
    if ($ownerPid -lt 0) { return $null }
    [AlyvixVerify.Native]::Describe($ownerPid)
}

try {
    Add-Type -Path (Join-Path $BinDir 'AlyvixVerifyNative.dll')
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    Write-Result 'SYS' 'INFO' "the orchestrator probe runs as $($identity.Name) ($($identity.User.Value))"
    $testSession = [AlyvixVerify.Native]::Sessions() | Where-Object { $_.User -and $_.User.Split('\')[-1] -eq $params.TestUser -and $_.State -eq 0 } | Select-Object -First 1

    Invoke-Check 'A3' {
        $rows = @([AlyvixVerify.Native]::Processes())
        $users = @{}
        foreach ($session in [AlyvixVerify.Native]::Sessions()) { if ($session.User) { $users[$session.Id] = $session.User } }
        # Every desktop session with a user, not only the test user's: the admin's own session is
        # "another user" for the service too.
        foreach ($id in @($users.Keys | Sort-Object)) {
            $own = @($rows | Where-Object { $_.SessionId -eq $id })
            $described = @($own | ForEach-Object { [AlyvixVerify.Native]::Describe($_.Pid) })
            $failed = @($described | Where-Object { -not $_.Sid })
            $owners = @($described | Where-Object { $_.Sid } | Group-Object -Property Account | ForEach-Object { "$($_.Name) x$($_.Count)" })
            $errors = @($failed | ForEach-Object { $pid0 = $_.Pid; $name = ($own | Where-Object { $_.Pid -eq $pid0 }).Name; "$name/$pid0=$($_.Error)" })
            Write-Result 'A3s' 'INFO' ("session {0} ({1}): {2} processes, owner read for {3}; owners: {4}; errors: {5}" -f $id, $users[$id], $own.Count,
                ($own.Count - $failed.Count), ($owners -join ', '), $(if ($errors) { $errors -join ', ' } else { 'none' }))
        }
        if (-not $testSession) {
            Write-Result 'A3' 'SKIP' 'no session of the test user (see the SESS line); the A3s lines above still show other sessions'
            return
        }
        $own = @($rows | Where-Object { $_.SessionId -eq $testSession.Id })
        $described = @($own | ForEach-Object { [AlyvixVerify.Native]::Describe($_.Pid) })
        $ofUser = @($described | Where-Object { $_.Sid -eq $params.TestUserSid })
        $withImage = @($ofUser | Where-Object { $_.Image -and $_.Started })
        # Session processes of the system, never of the user: they cannot run the agent.
        $systemNames = @('csrss.exe', 'dwm.exe', 'fontdrvhost.exe', 'winlogon.exe', 'LogonUI.exe')
        $failedNames = @($own | Where-Object { $p = $_.Pid; @($described | Where-Object { $_.Pid -eq $p -and -not $_.Sid }).Count -gt 0 } | ForEach-Object { $_.Name })
        $unexpected = @($failedNames | Where-Object { $systemNames -notcontains $_ })
        $detail = "session {0}: {1} processes, {2} of the test user (image and start time read for {3}), owner not readable: {4} ({5})" -f `
            $testSession.Id, $own.Count, $ofUser.Count, $withImage.Count, $failedNames.Count, $(if ($failedNames) { $failedNames -join ', ' } else { 'none' })
        if ($ofUser.Count -gt 0 -and $withImage.Count -eq $ofUser.Count -and $unexpected.Count -eq 0) { Write-Result 'A3' 'PASS' $detail }
        else { Write-Result 'A3' 'FAIL' $detail }
    }

    Invoke-Check 'A21' {
        $listener = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, [int]$params.ListenPort)
        $listener.Start()
        try {
            Set-Content -Path (Join-Path $params.WebDir 'listening.txt') -Value $params.ListenPort -Encoding Ascii
            $seen = @{}
            $deadline = (Get-Date).AddSeconds(150)
            while ($seen.Count -lt 2 -and (Get-Date) -lt $deadline) {
                if (-not $listener.Pending()) { Start-Sleep -Milliseconds 300; continue }
                $client = $listener.AcceptTcpClient()
                try {
                    # Identify first, while the connection is open; the claim is read only to label the line.
                    $peer = Get-Peer $client ([int]$params.ListenPort)
                    $stream = $client.GetStream()
                    $stream.ReadTimeout = 10000
                    $claim = (New-Object IO.StreamReader($stream)).ReadLine()
                    $role, $claimedPid = "$claim".Split(' ')
                    if (-not $peer) {
                        Write-Result 'A21' 'FAIL' "connection of '$claim': no owner PID found in GetExtendedTcpTable"
                        continue
                    }
                    $seen[$role] = $true
                    $detail = "peer {0}: pid {1} (claimed {2}), account {3} ({4}), image {5}, started {6}, Administrators enabled: {7}{8}" -f `
                        $role, $peer.Pid, $claimedPid, $peer.Account, $peer.Sid, $peer.Image, $peer.Started, $peer.AdminEnabled,
                        $(if ($peer.Error) { ", errors: $($peer.Error)" } else { '' })
                    $complete = ([string]$peer.Pid -eq $claimedPid) -and $peer.Image -and $peer.Started -and -not $peer.Error
                    if ($role -eq 'web') {
                        $ok = $complete -and $peer.Sid -eq $params.WebSid -and -not $peer.AdminEnabled
                        Write-Result 'A21' $(if ($ok) { 'PASS' } else { 'FAIL' }) $detail
                    } elseif ($role -eq 'admin') {
                        $ok = $complete -and $peer.AdminEnabled
                        Write-Result 'A21b' $(if ($ok) { 'PASS' } else { 'FAIL' }) $detail
                    }
                } finally { $client.Close() }
            }
            if (-not $seen.ContainsKey('web')) { Write-Result 'A21' 'FAIL' 'the web server probe did not connect within 150 s (see the A22 lines)' }
            if (-not $seen.ContainsKey('admin')) { Write-Result 'A21b' 'FAIL' 'the elevated script did not connect within 150 s' }
        } finally { $listener.Stop() }
    }

    Invoke-Check 'A24' {
        Add-Type -AssemblyName System.Security
        $secret = New-Object byte[] 32
        $random = [Security.Cryptography.RandomNumberGenerator]::Create()
        try { $random.GetBytes($secret) } finally { $random.Dispose() }
        $entropy = [Text.Encoding]::UTF8.GetBytes($params.DpapiEntropy)
        $blob = [Security.Cryptography.ProtectedData]::Protect($secret, $entropy, [Security.Cryptography.DataProtectionScope]::LocalMachine)
        [IO.File]::WriteAllBytes((Join-Path $params.OutDir 'dpapi_blob.bin'), $blob)
        [IO.File]::WriteAllText((Join-Path $params.OutDir 'dpapi_expected.txt'), [Convert]::ToBase64String($secret))
        Write-Result 'A24s' 'INFO' "LocalSystem protected 32 bytes with DPAPI machine scope ($($blob.Length) bytes of blob)"
    }

    # Last, because it ends the session that A3 needs.
    Invoke-Check 'A2f' {
        if (-not $testSession) {
            Write-Result 'A2f' 'SKIP' 'no session of the test user to log off (see the SESS line)'
            return
        }
        $id = $testSession.Id
        [AlyvixVerify.Native]::Logoff($id)
        $deadline = (Get-Date).AddSeconds(60)
        do {
            Start-Sleep -Seconds 2
            $still = [AlyvixVerify.Native]::Sessions() | Where-Object { $_.Id -eq $id -and $_.User }
        } while ($still -and (Get-Date) -lt $deadline)
        if ($still) { Write-Result 'A2f' 'FAIL' "WTSLogoffSession accepted, but session $id still has a user after 60 s" }
        else { Write-Result 'A2f' 'PASS' "LocalSystem logged off session $id of the test user (WTSLogoffSession)" }
    }
} catch {
    Write-Result 'SYS' 'FAIL' ("{0}: {1}" -f $_.Exception.GetType().Name, $_.Exception.Message)
} finally {
    Add-Content -Path $ResultFile -Encoding Ascii -Value 'DONE'
}
'@

# The Alyvix Web Server stand-in: NT SERVICE\AlyvixVerifyWeb, not an administrator, only
# SeChangeNotifyPrivilege. Results in web\probe_results.txt, the only folder it may write.
$WebProbeSource = $ProbeHead + @'
$ResultFile = Join-Path $params.WebDir 'probe_results.txt'

function Test-Denied([scriptblock]$Body) {
    try { & $Body; return $false }
    catch {
        $err = $_.Exception
        while ($err.InnerException) { $err = $err.InnerException }
        if ($err -is [UnauthorizedAccessException]) { return $true }
        throw
    }
}

try {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    Invoke-Check 'A22a' {
        $admin = (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.SecurityIdentifier]'S-1-5-32-544')
        $privileges = @(whoami.exe /priv /fo csv | ConvertFrom-Csv | ForEach-Object { @($_.PSObject.Properties)[0].Value })
        $detail = "runs as $($identity.Name) ($($identity.User.Value)), privileges: $($privileges -join ', '), Administrators: $admin"
        if (-not $admin -and $identity.User.Value -eq $params.WebSid) { Write-Result 'A22a' 'PASS' $detail }
        else { Write-Result 'A22a' 'FAIL' $detail }
    }

    Invoke-Check 'A22b' {
        $listener = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Any, 443)
        try {
            $listener.Start()
            Write-Result 'A22b' 'PASS' 'bound 0.0.0.0:443 without administrator rights'
        } catch {
            $err = $_.Exception
            while ($err.InnerException) { $err = $err.InnerException }
            $code = if ($err -is [Net.Sockets.SocketException]) { [string]$err.SocketErrorCode } else { $err.GetType().Name }
            if ($code -ne 'AddressAlreadyInUse') { throw }
            $other = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Any, 0)
            $other.Start()
            $port = ([Net.IPEndPoint]$other.LocalEndpoint).Port
            $other.Stop()
            Write-Result 'A22b' 'INFO' "port 443 is used by another program on this machine (see the PORT line); binding 0.0.0.0:$port works without administrator rights"
        } finally { $listener.Stop() }
    }

    Invoke-Check 'A22c' {
        $file = Join-Path $params.ConfigDir 'config_test.json'
        $content = [IO.File]::ReadAllText($file)
        $writeDenied = Test-Denied { [IO.File]::AppendAllText($file, ' ') }
        $detail = "read a file granted Read by ACL ($($content.Length) chars); writing it denied: $writeDenied"
        Write-Result 'A22c' $(if ($writeDenied) { 'PASS' } else { 'FAIL' }) $detail
    }

    Invoke-Check 'A22d' {
        $file = Join-Path $params.WebDir 'log_test.txt'
        [IO.File]::WriteAllText($file, 'log line')
        Write-Result 'A22d' 'PASS' 'wrote a file in its own log folder (Modify by ACL)'
    }

    Invoke-Check 'A22e' {
        $listDenied = Test-Denied { [void][IO.Directory]::GetFileSystemEntries($params.TenantDir) }
        $readDenied = Test-Denied { [void][IO.File]::ReadAllText((Join-Path $params.TenantDir 'testcase.alyvix')) }
        $detail = "tenant folder: listing denied: $listDenied, reading a test case denied: $readDenied"
        Write-Result 'A22e' $(if ($listDenied -and $readDenied) { 'PASS' } else { 'FAIL' }) $detail
    }

    Invoke-Check 'A22f' {
        $listDenied = Test-Denied { [void][IO.Directory]::GetFileSystemEntries($params.SecretsDir) }
        $readDenied = Test-Denied { [void][IO.File]::ReadAllBytes((Join-Path $params.SecretsDir 'master.key')) }
        $detail = "secrets folder: listing denied: $listDenied, reading master.key denied: $readDenied"
        Write-Result 'A22f' $(if ($listDenied -and $readDenied) { 'PASS' } else { 'FAIL' }) $detail
    }

    Invoke-Check 'A21c' {
        $flag = Join-Path $params.WebDir 'listening.txt'
        $deadline = (Get-Date).AddSeconds(120)
        while (-not (Test-Path $flag) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
        if (-not (Test-Path $flag)) { Write-Result 'A21c' 'FAIL' 'the orchestrator probe did not start listening within 120 s'; return }
        $client = New-Object Net.Sockets.TcpClient
        try {
            $client.Connect('127.0.0.1', [int]$params.ListenPort)
            $writer = New-Object IO.StreamWriter($client.GetStream())
            $writer.AutoFlush = $true
            $writer.WriteLine("web $PID")
            # Keep the connection open until the orchestrator probe closes it.
            $client.GetStream().ReadTimeout = 30000
            try { [void]$client.GetStream().ReadByte() } catch { }
        } finally { $client.Close() }
    }
} catch {
    Write-Result 'WEB' 'FAIL' ("{0}: {1}" -f $_.Exception.GetType().Name, $_.Exception.Message)
} finally {
    Add-Content -Path $ResultFile -Encoding Ascii -Value 'DONE'
}
'@

function Set-FolderAcl([string]$Path, [hashtable]$Entries) {
    # Protected DACL: only the given SIDs, with the given rights, inherited by everything below.
    if (-not (Test-Path $Path)) { New-Item -ItemType Directory -Path $Path -Force | Out-Null }
    $security = New-Object System.Security.AccessControl.DirectorySecurity
    $security.SetAccessRuleProtection($true, $false)
    foreach ($sid in $Entries.Keys) {
        $identity = New-Object Security.Principal.SecurityIdentifier($sid)
        $security.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($identity, $Entries[$sid], 'ContainerInherit, ObjectInherit', 'None', 'Allow')))
    }
    [IO.Directory]::SetAccessControl($Path, $security)
}

function Get-VirtualAccountSid([string]$ServiceName) {
    # NT SERVICE\<name> is S-1-5-80 followed by the SHA-1 of the upper-case name (UTF-16LE).
    $sha1 = [Security.Cryptography.SHA1]::Create()
    try { $hash = $sha1.ComputeHash([Text.Encoding]::Unicode.GetBytes($ServiceName.ToUpperInvariant())) }
    finally { $sha1.Dispose() }
    $parts = 0..4 | ForEach-Object { [BitConverter]::ToUInt32($hash, $_ * 4) }
    'S-1-5-80-' + ($parts -join '-')
}

function Get-AdministratorsGroupName {
    $account = (New-Object Security.Principal.SecurityIdentifier($AdministratorsSid)).Translate([Security.Principal.NTAccount]).Value
    $account.Split('\')[-1]
}

function Invoke-Native([string]$What, [scriptblock]$Command) {
    # Windows PowerShell turns stderr lines of native programs into errors when 'Stop' is set.
    $ErrorActionPreference = 'Continue'
    $output = & $Command 2>&1
    if ($LASTEXITCODE -ne 0) { throw "$What failed (exit code $LASTEXITCODE): $output" }
}

function Invoke-Section([string]$Check, [scriptblock]$Body) {
    try { & $Body } catch { Write-Result $Check 'FAIL' ("{0} (line {1})" -f $_.Exception.Message, $_.InvocationInfo.ScriptLineNumber) }
}

function Build-Assembly([string]$Source, [string]$Output, [bool]$Executable, [string[]]$References) {
    # CodeDom writes the file without loading it, so the work folder can be deleted at the end.
    $provider = New-Object Microsoft.CSharp.CSharpCodeProvider
    $options = New-Object System.CodeDom.Compiler.CompilerParameters
    $options.OutputAssembly = $Output
    $options.GenerateExecutable = $Executable
    $options.GenerateInMemory = $false
    if ($Executable) { $options.CompilerOptions = '/target:winexe' }
    foreach ($reference in @('System.dll') + $References) { [void]$options.ReferencedAssemblies.Add($reference) }
    $result = $provider.CompileAssemblyFromSource($options, $Source)
    if ($result.Errors.HasErrors) {
        throw ("cannot compile {0}: {1}" -f $Output, (@($result.Errors | ForEach-Object { $_.ToString() }) -join '; '))
    }
}

function Get-JsonValue($Object, [string[]]$Path) {
    foreach ($name in $Path) {
        if ($null -eq $Object) { return $null }
        $property = $Object.PSObject.Properties[$name]
        if (-not $property) { return $null }
        $Object = $property.Value
    }
    $Object
}

function Get-RegistryValue([string]$Path, [string]$Name) {
    # $null when the key or the value is missing (strict mode refuses a property of $null).
    $item = Get-ItemProperty -Path $Path -Name $Name -ErrorAction SilentlyContinue
    if ($null -eq $item) { return $null }
    $item.$Name
}

function Stop-AndDeleteService([string]$Name) {
    $service = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if ($service -and $service.Status -ne 'Stopped') { Stop-Service -Name $Name -Force }
    [AlyvixVerify.Native]::DeleteServiceIfPresent($Name)
}

function Remove-Profile([string]$Sid) {
    Get-CimInstance -ClassName Win32_UserProfile -Filter "SID='$Sid'" | Remove-CimInstance
}

function Remove-VerifyObjects {
    # Idempotent: also removes what a previous, interrupted run (of this or the older version) left.
    $steps = [ordered]@{
        'stop the client process' = {
            if ($script:RdpClient -and -not $script:RdpClient.HasExited) {
                $script:RdpClient.Kill()
                # The client holds rdp_password.txt open as its standard input until it is gone.
                $null = $script:RdpClient.WaitForExit(10000)
            }
        }
        'close the test connection' = {
            if ($script:AdminClient) { $script:AdminClient.Close(); $script:AdminClient = $null }
        }
        'log off the test user' = {
            [AlyvixVerify.Native]::Sessions() | Where-Object { $_.User -and $_.User.Split('\')[-1] -eq $TestUser } |
                ForEach-Object { [AlyvixVerify.Native]::Logoff($_.Id) }
        }
        'stop and delete the services' = {
            foreach ($name in $SystemService, $WebService, $OldService) { Stop-AndDeleteService $name }
        }
        'remove the old virtual account from Administrators' = {
            [AlyvixVerify.Native]::RemoveFromLocalGroup((Get-AdministratorsGroupName), (Get-VirtualAccountSid $OldService))
        }
        'delete the virtual account profiles' = {
            foreach ($name in $WebService, $OldService) { Remove-Profile (Get-VirtualAccountSid $name) }
        }
        'delete the old scheduled task and registry key' = {
            Get-ScheduledTask -TaskName $OldTaskName -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false
            if (Test-Path $OldRegistryKey) { Remove-Item -Path $OldRegistryKey -Recurse -Force }
        }
        'delete the test user and its profile' = {
            $user = Get-LocalUser -Name $TestUser -ErrorAction SilentlyContinue
            if ($user) {
                $sid = $user.SID.Value
                Remove-LocalUser -SID $user.SID
                $deadline = (Get-Date).AddSeconds(60)
                do {
                    $userProfile = Get-CimInstance -ClassName Win32_UserProfile -Filter "SID='$sid'"
                    if (-not $userProfile) { break }
                    try { $userProfile | Remove-CimInstance; break } catch { Start-Sleep -Seconds 3 }
                } while ((Get-Date) -lt $deadline)
            }
        }
        'restore the audit policy saved by the older version' = {
            if (Test-Path $AuditBackup) {
                Invoke-Native 'auditpol /restore' { auditpol.exe /restore "/file:$AuditBackup" }
                Remove-Item -Path $AuditBackup -Force
            }
            if (Test-Path $FullPrivilegeBackup) {
                $saved = (Get-Content -Path $FullPrivilegeBackup -Raw).Trim()
                if ($saved -eq 'absent') {
                    Remove-ItemProperty -Path $LsaKey -Name 'FullPrivilegeAuditing' -ErrorAction SilentlyContinue
                } else {
                    [byte[]]$bytes = $saved.Split(',') | ForEach-Object { [byte]$_ }
                    Set-ItemProperty -Path $LsaKey -Name 'FullPrivilegeAuditing' -Value $bytes -Type Binary
                }
                Remove-Item -Path $FullPrivilegeBackup -Force
            }
        }
        'delete the work folder' = {
            if (Test-Path $WorkDir) {
                # Some test files allow only SYSTEM. DeleteFile still works through "delete
                # subfolders and files" on the folder; Remove-Item would first try to change their
                # attributes and fail.
                Get-ChildItem -Path $WorkDir -Recurse -Force -File | ForEach-Object { [IO.File]::Delete($_.FullName) }
                Remove-Item -Path $WorkDir -Recurse -Force
            }
        }
    }
    foreach ($step in $steps.GetEnumerator()) {
        try { & $step.Value } catch { Write-Warning ("cleanup, {0}: {1}" -f $step.Key, $_.Exception.Message) }
    }
}

function Find-AlyvixServer {
    if ($AlyvixServer) { return $AlyvixServer }
    # A build in the repository this script belongs to.
    $built = Join-Path $PSScriptRoot '..\..\target\release\alyvix-server.exe'
    if (Test-Path $built) { return (Resolve-Path $built).Path }
    $null
}

function Read-AlyvixConfig {
    $file = Join-Path $env:ProgramData 'Alyvix\config.json'
    if (-not (Test-Path $file)) { return $null }
    Get-Content -Path $file -Raw | ConvertFrom-Json
}

function Test-AgentPython($Config) {
    $agentScript = Join-Path $PSScriptRoot 'verify_agent.py'
    $pythonFolder = $PythonHome
    if (-not $pythonFolder) {
        # Same order as the server: system.python_home, then the old server.python_home.
        $pythonFolder = @((Get-JsonValue $Config 'system', 'python_home'), (Get-JsonValue $Config 'server', 'python_home')) |
            Where-Object { $_ } | Select-Object -First 1
    }
    $python = if ($pythonFolder) { Join-Path $pythonFolder 'python.exe' } else { 'python.exe' }
    if (-not (Get-Command $python -ErrorAction SilentlyContinue)) {
        Write-Result 'A15' 'SKIP' "Python not found ($python): pass -PythonHome"
        return
    }
    # -s: without the user's own site-packages, as an agent account would see this Python.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { $lines = @(& $python -s $agentScript 2>&1 | ForEach-Object { "$_" }) }
    finally { $ErrorActionPreference = $previous }
    foreach ($line in $lines) {
        if ($line -match '^(A15\w*|A20)\s+(PASS|FAIL|SKIP|INFO)\s+(.*)$') { Write-Result $Matches[1] $Matches[2] $Matches[3] }
        elseif ($line.Trim()) { Write-Result 'A15' 'INFO' "python: $line" }
    }
}

function Write-RdpSecurity {
    $key = 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp'
    $layer = Get-RegistryValue $key 'SecurityLayer'
    $nla = Get-RegistryValue $key 'UserAuthentication'
    $names = @{ 0 = 'RDP (standard security)'; 1 = 'negotiate'; 2 = 'TLS' }
    $layerName = if ($null -eq $layer) { 'not set (negotiate)' } else { $names[[int]$layer] }
    Write-Result 'A26s' 'INFO' "RDP-Tcp SecurityLayer: $layerName, NLA (UserAuthentication): $nla"
}

function Start-TestUserSession {
    $server = Find-AlyvixServer
    $rdpEnabled = (Get-RegistryValue 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' 'fDenyTSConnections') -eq 0
    if (-not $rdpEnabled) {
        Write-Result 'SESS' 'SKIP' 'Remote Desktop is disabled on this machine: A2f, A3 and A26 cannot be checked'
        return
    }
    if (-not $server -or -not (Test-Path $server)) {
        Write-Result 'SESS' 'SKIP' 'alyvix-server.exe not found: pass -AlyvixServer; A2f, A3 and A26 cannot be checked'
        return
    }
    $session = $null
    # Read by the client as its standard input, so it stays open while the client runs; the cleanup
    # removes it with the work folder (out\ is for SYSTEM and Administrators only).
    $passwordFile = Join-Path $OutDir 'rdp_password.txt'
    Set-Content -Path $passwordFile -Value $script:TestPassword -Encoding Ascii
    $script:RdpClient = Start-Process -FilePath $server -PassThru -NoNewWindow `
        -ArgumentList '--client-rdp', '--username', $TestUser, '--duration', '900' `
        -RedirectStandardInput $passwordFile `
        -RedirectStandardOutput (Join-Path $OutDir 'rdp_out.txt') `
        -RedirectStandardError (Join-Path $OutDir 'rdp_err.txt')
    $deadline = (Get-Date).AddSeconds(180)
    while ((Get-Date) -lt $deadline -and -not $script:RdpClient.HasExited) {
        $session = [AlyvixVerify.Native]::Sessions() | Where-Object { $_.User -and $_.User.Split('\')[-1] -eq $TestUser -and $_.State -eq 0 }
        # Give the shell a few seconds to start the user's processes (A3 looks at them).
        if ($session) { Start-Sleep -Seconds 15; break }
        Start-Sleep -Seconds 2
    }
    if ($session) {
        Write-Result 'SESS' 'INFO' "test user logged on through RDP ($server) in session $($session.Id)"
        Write-Result 'A26' 'PASS' 'the RDP logon completed; IronRDP offers only TLS and CredSSP, refuses standard RDP security and fails when the server picks another protocol (ironrdp-connector connection.rs), so the link was encrypted'
    } else {
        $errors = (Get-Content -Path (Join-Path $OutDir 'rdp_err.txt') -Raw -ErrorAction SilentlyContinue) -replace '\s+', ' '
        Write-Result 'SESS' 'SKIP' "the RDP logon of the test user did not complete: $errors; A2f, A3 and A26 cannot be checked"
    }
}

function New-TestFolders([string]$WebSid, [string]$TestUserSid) {
    $admins = @{ $AdministratorsSid = 'FullControl'; $SystemSid = 'FullControl' }
    # bin: the web service account must run the host program and read its probe.
    $bin = $admins.Clone(); $bin[$WebSid] = 'ReadAndExecute'
    Set-FolderAcl $BinDir $bin
    Set-FolderAcl $OutDir $admins
    # web: its log folder, the only place it may write.
    $web = $admins.Clone(); $web[$WebSid] = 'Modify'
    Set-FolderAcl $WebDir $web
    # config: read only for the web server.
    $config = $admins.Clone(); $config[$WebSid] = 'Read'
    Set-FolderAcl $ConfigDir $config
    Set-Content -Path (Join-Path $ConfigDir 'config_test.json') -Value '{"server": {"port": 443}}' -Encoding Ascii
    # tenant: only the tenant's agent accounts besides admins.
    $tenant = $admins.Clone(); if ($TestUserSid) { $tenant[$TestUserSid] = 'Modify' }
    Set-FolderAcl $TenantDir $tenant
    Set-Content -Path (Join-Path $TenantDir 'testcase.alyvix') -Value '{}' -Encoding Ascii
    # secrets: SYSTEM and Administrators only.
    Set-FolderAcl $SecretsDir $admins
    Set-Content -Path (Join-Path $SecretsDir 'master.key') -Value 'not a real key' -Encoding Ascii
}

function Wait-Done([string]$File, [datetime]$Deadline) {
    do {
        $lines = @(Get-Content -Path $File -ErrorAction SilentlyContinue)
        if ($lines -contains 'DONE') { return $lines }
        Start-Sleep -Seconds 2
    } while ((Get-Date) -lt $Deadline)
    $lines
}

function Invoke-Probes([string]$WebSid, [string]$TestUserSid) {
    $hostExe = Join-Path $BinDir 'AlyvixVerifyHost.exe'
    Build-Assembly -Source $HostSource -Output $hostExe -Executable $true -References @('System.ServiceProcess.dll')
    Build-Assembly -Source $NativeSource -Output (Join-Path $BinDir 'AlyvixVerifyNative.dll') -Executable $false -References @()
    Set-Content -Path (Join-Path $BinDir 'probe_system.ps1') -Value $SystemProbeSource -Encoding UTF8
    Set-Content -Path (Join-Path $BinDir 'probe_web.ps1') -Value $WebProbeSource -Encoding UTF8

    # A free loopback port for the orchestrator probe's listener.
    $free = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, 0)
    $free.Start(); $port = ([Net.IPEndPoint]$free.LocalEndpoint).Port; $free.Stop()

    $params = [ordered]@{
        TestUser = $TestUser
        TestUserSid = $TestUserSid
        WebSid = $WebSid
        ListenPort = $port
        OutDir = $OutDir
        WebDir = $WebDir
        ConfigDir = $ConfigDir
        TenantDir = $TenantDir
        SecretsDir = $SecretsDir
        DpapiEntropy = $DpapiEntropy
    }
    $params | ConvertTo-Json | Set-Content -Path (Join-Path $BinDir 'probe_params.json') -Encoding UTF8

    # The web server probe needs the port 443 check explained when something else holds it.
    $holder = Get-NetTCPConnection -LocalPort 443 -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($holder) {
        $process = Get-Process -Id $holder.OwningProcess -ErrorAction SilentlyContinue
        Write-Result 'PORT' 'INFO' ("port 443 is in use by pid {0} ({1})" -f $holder.OwningProcess, $(if ($process) { $process.ProcessName } else { 'unknown' }))
    }

    [AlyvixVerify.Native]::CreateService($SystemService, "`"$hostExe`" probe_system.ps1", $null, $null)
    [AlyvixVerify.Native]::CreateService($WebService, "`"$hostExe`" probe_web.ps1", "NT SERVICE\$WebService", @('SeChangeNotifyPrivilege'))
    $resolved = (New-Object Security.Principal.NTAccount("NT SERVICE\$WebService")).Translate([Security.Principal.SecurityIdentifier]).Value
    if ($resolved -ne $WebSid) { Write-Result 'A22' 'INFO' "the web probe account resolves to $resolved, not to the computed $WebSid" }

    $systemResults = Join-Path $OutDir 'probe_results.txt'
    $webResults = Join-Path $WebDir 'probe_results.txt'
    try { Start-Service -Name $SystemService }
    catch { Write-Result 'SYS' 'FAIL' "the LocalSystem probe service did not start: $($_.Exception.Message)"; return }
    try { Start-Service -Name $WebService }
    catch { Write-Result 'A22' 'FAIL' "the service did not start as NT SERVICE\$WebService (not admin, only SeChangeNotifyPrivilege): $($_.Exception.Message)" }

    # This elevated script is the "web server started by hand by an administrator".
    $flag = Join-Path $WebDir 'listening.txt'
    $deadline = (Get-Date).AddSeconds(120)
    while (-not (Test-Path $flag) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
    if (Test-Path $flag) {
        $script:AdminClient = New-Object Net.Sockets.TcpClient
        $script:AdminClient.Connect('127.0.0.1', $port)
        $writer = New-Object IO.StreamWriter($script:AdminClient.GetStream())
        $writer.AutoFlush = $true
        $writer.WriteLine("admin $PID")
    }

    $deadline = (Get-Date).AddSeconds(300)
    $webLines = Wait-Done $webResults $deadline
    $systemLines = Wait-Done $systemResults $deadline
    if ($script:AdminClient) { $script:AdminClient.Close(); $script:AdminClient = $null }
    foreach ($line in @($webLines) + @($systemLines)) {
        if ($line -and $line -ne 'DONE') { $Results.Add($line); Write-Host $line }
    }
    if (@($webLines) -notcontains 'DONE') { Write-Result 'WEB' 'FAIL' 'the web server probe did not finish within 300 s' }
    if (@($systemLines) -notcontains 'DONE') { Write-Result 'SYS' 'FAIL' 'the orchestrator probe did not finish within 300 s' }
    foreach ($name in $WebService, $SystemService) { Stop-Service -Name $name -Force -ErrorAction SilentlyContinue }
}

function Test-DpapiFromAdmin {
    $blobFile = Join-Path $OutDir 'dpapi_blob.bin'
    $expectedFile = Join-Path $OutDir 'dpapi_expected.txt'
    if (-not (Test-Path $blobFile)) { Write-Result 'A24' 'SKIP' 'the orchestrator probe wrote no DPAPI blob (see the SYS lines)'; return }
    Add-Type -AssemblyName System.Security
    $entropy = [Text.Encoding]::UTF8.GetBytes($DpapiEntropy)
    $plain = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($blobFile), $entropy, [Security.Cryptography.DataProtectionScope]::LocalMachine)
    $expected = (Get-Content -Path $expectedFile -Raw).Trim()
    if ([Convert]::ToBase64String($plain) -eq $expected) {
        Write-Result 'A24' 'PASS' 'a DPAPI machine-scope blob made by LocalSystem was decrypted by this elevated administrator (manual --orchestrator); another machine cannot, by design of the machine key'
    } else {
        Write-Result 'A24' 'FAIL' 'the blob decrypted to different bytes'
    }
}

# --- main -----------------------------------------------------------------------------------

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'Run this script from an elevated PowerShell (Run as administrator).'
    exit 1
}

$computer = Get-CimInstance -ClassName Win32_ComputerSystem
$os = Get-CimInstance -ClassName Win32_OperatingSystem
Write-Result 'HOST' 'INFO' ("{0}, {1} build {2}, domain joined: {3}, PowerShell {4}, run by {5}" -f $env:COMPUTERNAME, $os.Caption, $os.BuildNumber, $computer.PartOfDomain, $PSVersionTable.PSVersion, $identity.Name)

$script:RdpClient = $null
$script:AdminClient = $null
$script:TestPassword = $null

# In memory for this session; the LocalSystem probe gets its own copy as a DLL file. The same
# source loads again without error; a changed one cannot replace the types already in this session.
try { Add-Type -TypeDefinition $NativeSource }
catch {
    Write-Host 'Another version of this script was already run in this PowerShell window: open a new elevated window and run it again.'
    exit 1
}

try {
    Remove-VerifyObjects
    Set-FolderAcl $WorkDir @{ $AdministratorsSid = 'FullControl'; $SystemSid = 'FullControl' }
    $webSid = Get-VirtualAccountSid $WebService

    Invoke-Section 'A15' { Test-AgentPython (Read-AlyvixConfig) }
    Invoke-Section 'A26' { Write-RdpSecurity }

    $script:testUserSidValue = $null
    Invoke-Section 'SESS' {
        $bytes = New-Object byte[] 18
        $random = [Security.Cryptography.RandomNumberGenerator]::Create()
        try { $random.GetBytes($bytes) } finally { $random.Dispose() }
        $script:TestPassword = 'Av1-' + [Convert]::ToBase64String($bytes).Replace('+', 'x').Replace('/', 'y')
        $securePassword = ConvertTo-SecureString -String $script:TestPassword -AsPlainText -Force
        New-LocalUser -Name $TestUser -Password $securePassword -PasswordNeverExpires -AccountNeverExpires `
            -Description 'Temporary user of verify_windows.ps1' | Out-Null
        Add-LocalGroupMember -SID $RemoteDesktopUsersSid -Member $TestUser
        $script:testUserSidValue = (Get-LocalUser -Name $TestUser).SID.Value
    }
    $testUserSid = $script:testUserSidValue

    Invoke-Section 'FOLDERS' { New-TestFolders $webSid $testUserSid }
    if ($testUserSid) { Invoke-Section 'SESS' { Start-TestUserSession } }

    Invoke-Section 'PROBES' { Invoke-Probes $webSid $testUserSid }
    Invoke-Section 'A24' { Test-DpapiFromAdmin }
} finally {
    Write-Host 'Cleaning up...'
    Remove-VerifyObjects
    $Results | Set-Content -Path $ReportFile -Encoding Ascii
    Write-Host "Report written to $ReportFile"
}
