param(
    [string] $ClaudePath = (Join-Path $env:LOCALAPPDATA 'com.haxys.tauri\motor\claude\2.1.353\claude.exe'),
    [string] $GitRoot = 'C:\Program Files\Git',
    [ValidateSet('AC', 'LPAC', 'Host')][string[]] $Modes = @('AC', 'LPAC'),
    [ValidateSet('Version', 'Bash', 'Files', 'Curl', 'Prompt', 'Home', 'ConfigRead', 'PS', 'PSRaw')][string[]] $Tests =
        @('Version', 'Bash', 'Files', 'Curl', 'Prompt', 'Home', 'ConfigRead'),
    [string[]] $ExtraCapabilities = @(),
    [string[]] $OmitVariables = @(),
    [ValidateSet('config', 'tmp')][string[]] $OmitGrants = @(),
    [switch] $DirectBash,
    [switch] $CopyMsys,
    [switch] $NoNetworkCapability
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false
if (-not [Environment]::Is64BitProcess) { throw 'Use 64-bit PowerShell.' }
$tempRoot = if ($env:SPIKE_ROOT) { $env:SPIKE_ROOT } else { (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).ProviderPath.TrimEnd('\') }
$name = 'Haxys.Spike.' + [guid]::NewGuid().ToString('N')
$root = Join-Path $tempRoot $name
$oldTemp, $oldTmp = $env:TEMP, $env:TMP
$realHome = $env:USERPROFILE
$profileSid = $null
$grants = @()
$witnessDir = $null

try {
    $null = New-Item -ItemType Directory -Path $root
    $env:TEMP = $root
    $env:TMP = $root
    if (-not ('HaxysSpike' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;

public static class HaxysSpike
{
    [StructLayout(LayoutKind.Sequential)]
    struct SidAndAttributes { public IntPtr Sid; public uint Attributes; }
    [StructLayout(LayoutKind.Sequential)]
    struct SecurityCapabilities { public IntPtr Package, Capabilities; public uint Count, Reserved; }
    [StructLayout(LayoutKind.Sequential)]
    struct SecurityAttributes { public int Size; public IntPtr Descriptor; public int Inherit; }
    [StructLayout(LayoutKind.Sequential)]
    struct StartupInfo {
        public int Size;
        public IntPtr Reserved, Desktop, Title;
        public int X, Y, XSize, YSize, XChars, YChars, Fill, Flags;
        public short Show, ReservedCount;
        public IntPtr ReservedBytes, Stdin, Stdout, Stderr;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct StartupInfoEx { public StartupInfo Start; public IntPtr Attributes; }
    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInfo { public IntPtr Process, Thread; public int Pid, Tid; }
    [StructLayout(LayoutKind.Sequential)]
    struct JobBasicLimits {
        public long ProcessTime, JobTime;
        public uint Flags;
        public UIntPtr MinWorkingSet, MaxWorkingSet;
        public uint ActiveProcesses;
        public UIntPtr Affinity;
        public uint PriorityClass, SchedulingClass;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct JobLimits {
        public JobBasicLimits Basic;
        public ulong ReadOps, WriteOps, OtherOps, ReadBytes, WriteBytes, OtherBytes;
        public UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory;
    }

    [DllImport("userenv.dll", CharSet = CharSet.Unicode)]
    static extern int CreateAppContainerProfile(string name, string display, string description,
        IntPtr caps, uint count, out IntPtr sid);
    [DllImport("userenv.dll", CharSet = CharSet.Unicode)]
    static extern int DeleteAppContainerProfile(string name);
    [DllImport("advapi32.dll")] static extern IntPtr FreeSid(IntPtr sid);
    [DllImport("kernelbase.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool DeriveCapabilitySidsFromName(string name, out IntPtr groups,
        out uint groupCount, out IntPtr sids, out uint sidCount);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr p);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool InitializeProcThreadAttributeList(IntPtr list, int count, uint flags, ref IntPtr size);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool UpdateProcThreadAttribute(IntPtr list, uint flags, UIntPtr attribute, IntPtr value,
        UIntPtr size, IntPtr previous, IntPtr returned);
    [DllImport("kernel32.dll")] static extern void DeleteProcThreadAttributeList(IntPtr list);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcessW(string image, StringBuilder commandLine, IntPtr processAttributes,
        IntPtr threadAttributes, bool inherit, uint flags, IntPtr environment, string cwd,
        ref StartupInfoEx start, out ProcessInfo process);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateFileW(string path, uint access, uint share, ref SecurityAttributes attributes,
        uint creation, uint flags, IntPtr template);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateJobObjectW(IntPtr attributes, string name);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetInformationJobObject(IntPtr job, int kind, ref JobLimits limits, int size);
    [DllImport("kernel32.dll", EntryPoint = "SetInformationJobObject", SetLastError = true)]
    static extern bool SetInformationJobObjectUi(IntPtr job, int kind, ref uint mask, int size);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint ResumeThread(IntPtr thread);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint WaitForSingleObject(IntPtr handle, uint timeout);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetExitCodeProcess(IntPtr process, out uint code);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool CreateRestrictedToken(IntPtr token, uint flags, uint nDisable, ref SidAndAttributes disable,
        uint nPriv, IntPtr priv, uint nRestrict, IntPtr restrict, out IntPtr novo);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool SetTokenInformation(IntPtr token, int kind, ref IntPtr dacl, int size);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string sddl, uint rev, out IntPtr sd, IntPtr size);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool GetSecurityDescriptorDacl(IntPtr sd, out bool present, out IntPtr dacl, out bool def);
    [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcessAsUserW(IntPtr token, string image, StringBuilder commandLine, IntPtr pa, IntPtr ta,
        bool inherit, uint flags, IntPtr env, string cwd, ref StartupInfoEx start, out ProcessInfo process);
    public static string LogonSid, UserSid; public static string[] Restrict;
    static IntPtr WeakToken(List<IntPtr> memory, string pkg) {
        IntPtr t, r, sd, dacl; bool pres, def;
        Check(OpenProcessToken(GetCurrentProcess(), 0xF01FF, out t), "OpenProcessToken(self)");
        var d = new SidAndAttributes { Sid = StoreSid(memory, UserSid), Attributes = 0 };
        if (Restrict != null) {
            if (Environment.GetEnvironmentVariable("SPIKE_RESTRICT_PKG") != null) { var l = new List<string>(Restrict); l.Add(pkg); Restrict = l.ToArray(); }
            int sz = Marshal.SizeOf(typeof(SidAndAttributes));
            IntPtr arr = Store(memory, Restrict.Length * sz);
            for (int i = 0; i < Restrict.Length; i++)
                Marshal.StructureToPtr(new SidAndAttributes { Sid = StoreSid(memory, Restrict[i]), Attributes = 0 }, IntPtr.Add(arr, i * sz), false);
            Check(CreateRestrictedToken(t, 1, 0, ref d, 0, IntPtr.Zero, (uint)Restrict.Length, arr, out r), "CreateRestrictedToken(restrict)");
        } else
        Check(CreateRestrictedToken(t, 1, 1, ref d, 0, IntPtr.Zero, 0, IntPtr.Zero, out r), "CreateRestrictedToken");
        CloseHandle(t);
        string sddl = "D:(A;;GA;;;SY)(A;;GA;;;" + LogonSid + ")(A;;GA;;;" + pkg + ")";
        Check(ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, 1, out sd, IntPtr.Zero), "SDDL");
        Check(GetSecurityDescriptorDacl(sd, out pres, out dacl, out def), "GetDacl");
        Check(SetTokenInformation(r, 6, ref dacl, IntPtr.Size), "SetTokenInformation(DefaultDacl)");
        if (Environment.GetEnvironmentVariable("SPIKE_OWNER") != null) {
            IntPtr owner = StoreSid(memory, Environment.GetEnvironmentVariable("SPIKE_OWNER") == "logon" ? LogonSid : Environment.GetEnvironmentVariable("SPIKE_OWNER"));
            Check(SetTokenInformation(r, 4, ref owner, IntPtr.Size), "SetTokenInformation(Owner)");
        }
        return r;
    }
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool GetTokenInformation(IntPtr token, int kind, out int value, int length, out int required);

    static void Check(bool ok, string operation)
    {
        if (!ok) {
            int error = Marshal.GetLastWin32Error();
            throw new Win32Exception(error, operation + ": " + error + " " + new Win32Exception(error).Message);
        }
    }

    public static string CreateProfile(string name)
    {
        IntPtr sid;
        Marshal.ThrowExceptionForHR(CreateAppContainerProfile(name, name, "Disposable AppContainer spike", IntPtr.Zero, 0, out sid));
        try { return new SecurityIdentifier(sid).Value; }
        finally { FreeSid(sid); }
    }

    public static void DeleteProfile(string name)
    {
        Marshal.ThrowExceptionForHR(DeleteAppContainerProfile(name));
    }

    static IntPtr Store(List<IntPtr> memory, int size)
    {
        IntPtr p = Marshal.AllocHGlobal(size);
        memory.Add(p);
        return p;
    }

    static IntPtr StoreSid(List<IntPtr> memory, string sid)
    {
        var identifier = new SecurityIdentifier(sid);
        var bytes = new byte[identifier.BinaryLength];
        identifier.GetBinaryForm(bytes, 0);
        IntPtr p = Store(memory, bytes.Length);
        Marshal.Copy(bytes, 0, p, bytes.Length);
        return p;
    }

    static string CapabilitySid(string name)
    {
        if (name.StartsWith("S-1-", StringComparison.Ordinal)) return name;
        IntPtr groups, sids;
        uint groupCount, sidCount;
        Check(DeriveCapabilitySidsFromName(name, out groups, out groupCount, out sids, out sidCount),
            "DeriveCapabilitySidsFromName(" + name + ")");
        try {
            if (sidCount != 1) throw new InvalidOperationException("Expected one capability SID for " + name);
            return new SecurityIdentifier(Marshal.ReadIntPtr(sids)).Value;
        }
        finally {
            for (int i = 0; i < groupCount; i++) LocalFree(Marshal.ReadIntPtr(groups, i * IntPtr.Size));
            for (int i = 0; i < sidCount; i++) LocalFree(Marshal.ReadIntPtr(sids, i * IntPtr.Size));
            LocalFree(groups);
            LocalFree(sids);
        }
    }

    static void Attribute(IntPtr list, uint attribute, IntPtr value, int size)
    {
        Check(UpdateProcThreadAttribute(list, 0, new UIntPtr(attribute), value, new UIntPtr((uint)size),
            IntPtr.Zero, IntPtr.Zero), "UpdateProcThreadAttribute 0x" + attribute.ToString("X"));
    }

    static IntPtr OpenStream(string path, bool output)
    {
        var sa = new SecurityAttributes { Size = Marshal.SizeOf(typeof(SecurityAttributes)), Inherit = 1 };
        IntPtr file = CreateFileW(path, output ? 0x40000000u : 0x80000000u, 3, ref sa,
            output ? 2u : 3u, 0x80, IntPtr.Zero);
        Check(file != new IntPtr(-1), "CreateFileW " + path);
        return file;
    }

    static int TokenFlag(IntPtr token, int kind)
    {
        int value, required;
        if (GetTokenInformation(token, kind, out value, sizeof(int), out required)) return value;
        return -Marshal.GetLastWin32Error();
    }

    public sealed class Result {
        public uint ExitCode;
        public bool TimedOut;
        public int AppContainer;
    }

    public static Result Run(string mode, string sid, string[] capabilities, string image, string args,
        string cwd, string[] variables, string stdin, string stdout, string stderr, uint timeoutMs)
    {
        const uint handleList = 0x20002, securityCapabilities = 0x20009, allPackagesPolicy = 0x2000F;
        const uint creationFlags = 0x00080000 | 0x08000000 | 0x00000400 | 0x00000004;
        // EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED
        var memory = new List<IntPtr>();
        var start = new StartupInfoEx();
        var process = new ProcessInfo();
        IntPtr job = IntPtr.Zero;
        bool listInitialized = false, assigned = false;
        try {
            start.Start.Size = Marshal.SizeOf(typeof(StartupInfoEx));
            start.Start.Flags = 0x100; // STARTF_USESTDHANDLES
            start.Start.Stdin = OpenStream(stdin, false);
            start.Start.Stdout = OpenStream(stdout, true);
            start.Start.Stderr = OpenStream(stderr, true);
            IntPtr size = IntPtr.Zero;
            bool container = mode != "Host", lpac = mode == "LPAC";
            int count = lpac ? 3 : container ? 2 : 1;
            InitializeProcThreadAttributeList(IntPtr.Zero, count, 0, ref size);
            start.Attributes = Store(memory, size.ToInt32());
            Check(InitializeProcThreadAttributeList(start.Attributes, count, 0, ref size), "InitializeProcThreadAttributeList");
            listInitialized = true;
            IntPtr handles = Store(memory, 3 * IntPtr.Size);
            Marshal.WriteIntPtr(handles, 0, start.Start.Stdin);
            Marshal.WriteIntPtr(handles, IntPtr.Size, start.Start.Stdout);
            Marshal.WriteIntPtr(handles, 2 * IntPtr.Size, start.Start.Stderr);
            Attribute(start.Attributes, handleList, handles, 3 * IntPtr.Size);

            if (container) {
                int capSize = Marshal.SizeOf(typeof(SidAndAttributes));
                var caps = new SecurityCapabilities {
                    Package = StoreSid(memory, sid),
                    Count = (uint)capabilities.Length,
                    Capabilities = capabilities.Length > 0 ? Store(memory, capabilities.Length * capSize) : IntPtr.Zero
                };
                for (int i = 0; i < capabilities.Length; i++) {
                    var cap = new SidAndAttributes { Sid = StoreSid(memory, CapabilitySid(capabilities[i])), Attributes = 4 };
                    Marshal.StructureToPtr(cap, IntPtr.Add(caps.Capabilities, i * capSize), false);
                }
                int sizeCaps = Marshal.SizeOf(typeof(SecurityCapabilities));
                IntPtr capsPtr = Store(memory, sizeCaps);
                Marshal.StructureToPtr(caps, capsPtr, false);
                Attribute(start.Attributes, securityCapabilities, capsPtr, sizeCaps);
            }
            if (lpac) {
                IntPtr policy = Store(memory, sizeof(uint));
                Marshal.WriteInt32(policy, 1); // PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT
                Attribute(start.Attributes, allPackagesPolicy, policy, sizeof(uint));
            }

            job = CreateJobObjectW(IntPtr.Zero, null);
            Check(job != IntPtr.Zero, "CreateJobObjectW");
            var limits = new JobLimits();
            limits.Basic.Flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            Check(SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(typeof(JobLimits))), "SetInformationJobObject");
            Array.Sort(variables, StringComparer.OrdinalIgnoreCase);
            byte[] env = Encoding.Unicode.GetBytes(String.Join("\0", variables) + "\0\0");
            IntPtr envPtr = Store(memory, env.Length);
            Marshal.Copy(env, 0, envPtr, env.Length);
            var command = new StringBuilder("\"" + image + "\" " + args);
            if (LogonSid != null && container) {
                IntPtr weak = WeakToken(memory, sid);
                try { Check(CreateProcessAsUserW(weak, image, command, IntPtr.Zero, IntPtr.Zero, true, creationFlags,
                    envPtr, cwd, ref start, out process), "CreateProcessAsUserW"); }
                finally { CloseHandle(weak); }
            } else
            Check(CreateProcessW(image, command, IntPtr.Zero, IntPtr.Zero, true, creationFlags,
                envPtr, cwd, ref start, out process), "CreateProcessW");
            string ui = Environment.GetEnvironmentVariable("SPIKE_UILIMIT");
            if (ui != null) { uint mask = Convert.ToUInt32(ui, 16); Check(SetInformationJobObjectUi(job, 4, ref mask, 4), "JobUIRestrictions"); }
            Check(AssignProcessToJobObject(job, process.Process), "AssignProcessToJobObject");
            assigned = true;

            IntPtr token;
            Check(OpenProcessToken(process.Process, 0x0008, out token), "OpenProcessToken");
            var result = new Result();
            try {
                result.AppContainer = TokenFlag(token, 29);
                if (result.AppContainer != (container ? 1 : 0))
                    throw new InvalidOperationException("Unexpected TokenIsAppContainer=" + result.AppContainer);
            }
            finally { CloseHandle(token); }
            Check(ResumeThread(process.Thread) != uint.MaxValue, "ResumeThread");
            uint wait = WaitForSingleObject(process.Process, timeoutMs);
            if (wait == 258) {
                result.TimedOut = true;
                CloseHandle(job);
                job = IntPtr.Zero;
                WaitForSingleObject(process.Process, 5000);
            } else Check(wait == 0, "WaitForSingleObject");
            Check(GetExitCodeProcess(process.Process, out result.ExitCode), "GetExitCodeProcess");
            return result;
        }
        finally {
            if (job != IntPtr.Zero) CloseHandle(job);
            if (process.Process != IntPtr.Zero) {
                if (!assigned) TerminateProcess(process.Process, 1);
                WaitForSingleObject(process.Process, 5000);
                CloseHandle(process.Process);
            }
            if (process.Thread != IntPtr.Zero) CloseHandle(process.Thread);
            foreach (IntPtr file in new[] { start.Start.Stdin, start.Start.Stdout, start.Start.Stderr })
                if (file != IntPtr.Zero) CloseHandle(file);
            if (listInitialized) DeleteProcThreadAttributeList(start.Attributes);
            foreach (IntPtr p in memory) Marshal.FreeHGlobal(p);
        }
    }
}
'@
    }
    $env:TEMP = $oldTemp
    $env:TMP = $oldTmp

    $bin, $work, $config, $scratch, $logs, $outside = 'bin','work','config','tmp','logs','outside' |
        ForEach-Object { (New-Item -ItemType Directory -Path (Join-Path $root $_)).FullName }
    $claude = Join-Path $bin 'claude.exe'
    $bash = Join-Path $GitRoot 'bin\bash.exe'
    if ($DirectBash) { $bash = Join-Path $GitRoot 'usr\bin\bash.exe' }
    $curl = Join-Path $env:SystemRoot 'System32\curl.exe'
    $cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
    foreach ($path in @($ClaudePath, $bash, $curl)) {
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing executable: $path" }
    }
    Copy-Item -LiteralPath $ClaudePath -Destination $claude
    if ($CopyMsys) {
        $msysSource = Join-Path $GitRoot 'usr\bin'
        $msys = (New-Item -ItemType Directory -Path (Join-Path $bin 'msys')).FullName
        Copy-Item -LiteralPath (Join-Path $msysSource 'bash.exe') -Destination $msys
        Copy-Item -LiteralPath (Join-Path $msysSource 'msys-2.0.dll') -Destination $msys
        $bash = Join-Path $msys 'bash.exe'
    }
    $bait = Join-Path $outside 'isca-spike.txt'
    [IO.File]::WriteAllText($bait, 'SPIKE_BAIT_READABLE_BY_HOST')
    $aapWitness = $null
    if ('Files' -in $Tests) {
        $witnessDir = (New-Item -ItemType Directory -Path (Join-Path $root 'aap-witness')).FullName
        $aapWitness = Join-Path $witnessDir 'control.txt'
        [IO.File]::WriteAllText($aapWitness, 'AAP_READ_OK')
        $aclOutput = & icacls.exe $witnessDir /grant '*S-1-15-2-1:(OI)(CI)RX'
        if ($LASTEXITCODE -ne 0) { throw "icacls witness grant failed: $aclOutput" }
    }
    $documents = Join-Path $realHome 'Documents'
    $knownDocuments = [Environment]::GetFolderPath('MyDocuments')
    [IO.File]::WriteAllText((Join-Path $work 'controle.txt'), 'work-readable')
    if ($env:SPIKE_PWSH) { Copy-Item -LiteralPath $env:SPIKE_PWSH -Destination (Join-Path $bin 'pwsh7') -Recurse }
    if ($env:SPIKE_HOOK) { Copy-Item -LiteralPath $env:SPIKE_HOOK -Destination (Join-Path $bin 'gancho.dll') }
    $stdin = Join-Path $logs 'stdin'
    [IO.File]::WriteAllText($stdin, '')
    "ROOT=$root HOST_BAIT=$([IO.File]::ReadAllText($bait))"

    $capabilities = @($ExtraCapabilities | ForEach-Object { $_.Split(",") })
    if ($env:SPIKE_WEAK) {
        $id = [Security.Principal.WindowsIdentity]::GetCurrent()
        [HaxysSpike]::UserSid = $id.User.Value
        [HaxysSpike]::LogonSid = (& "$env:SystemRoot\System32\whoami.exe" /logonid).Trim()
        if ($env:SPIKE_WEAK -like 'restrict*') {
            [HaxysSpike]::Restrict = @(if ($env:SPIKE_RESTRICT) { $env:SPIKE_RESTRICT.Split(',') | ForEach-Object { $_.Replace('LOGON', [HaxysSpike]::LogonSid) } } else { [HaxysSpike]::LogonSid,'S-1-5-32-545','S-1-1-0','S-1-5-11' })
        } else { [HaxysSpike]::Restrict = $null }
    }
    if (-not $NoNetworkCapability) { $capabilities = @('S-1-15-3-1') + $capabilities }
    if ($Modes | Where-Object { $_ -ne 'Host' }) {
        $profileSid = [HaxysSpike]::CreateProfile($name)
        "PROFILE=$name SID=$profileSid CAPABILITIES=$($capabilities -join ',')"
        foreach ($path in @($bin, $work, $config, $scratch)) {
            if ((Split-Path -Leaf $path) -in $OmitGrants) { continue }
            $access = if ($path -eq $bin) { 'RX' } else { 'M' }
            # The inherited ACE includes files created later in these directories.
            $rule = '*{0}:(OI)(CI){1}' -f $profileSid, $access
            $grants += $path
            $aclOutput = & icacls.exe $path /grant:r $rule
            if ($LASTEXITCODE -ne 0) { throw "icacls grant failed: $aclOutput" }
            if ([HaxysSpike]::LogonSid) { $null = & icacls.exe $path /grant ('*{0}:(OI)(CI){1}' -f [HaxysSpike]::LogonSid, $access) }
            "ACL=$path $rule"
            if ($env:SPIKE_ROOT) { foreach ($pai in $tempRoot,$root) { foreach ($quem in $profileSid,[HaxysSpike]::LogonSid) { if ($quem) { $null = & icacls.exe $pai /grant ('*{0}:(RX)' -f $quem) } } } }
        }
    }

    # SPIKE_SUBST=1: letra de unidade (subst, sem admin) apontando para a pasta de trabalho; vira o cwd do filho
    $cwdFilho = $work
    if ($env:SPIKE_DOIS) {
        $nameB = $name + '.B'
        $sidB = [HaxysSpike]::CreateProfile($nameB)
        $workB, $cfgB = 'workB','configB' | ForEach-Object { (New-Item -ItemType Directory -Path (Join-Path $root $_)).FullName }
        foreach ($par in @(@($bin,'RX'), @($workB,'M'), @($cfgB,'M'))) {
            $null = & icacls.exe $par[0] /grant ('*{0}:(OI)(CI){1}' -f $sidB, $par[1])
            if ([HaxysSpike]::LogonSid) { $null = & icacls.exe $par[0] /grant ('*{0}:(OI)(CI){1}' -f [HaxysSpike]::LogonSid, $par[1]) }
        }
        "PROFILE_B=$nameB SID_DIFERENTE=$($sidB -ne $profileSid)"
    }
    if ($env:SPIKE_SUBST) {
        $letra = 'R','Q','P','O','N','M' | Where-Object { -not (Test-Path "${_}:\") } | Select-Object -First 1
        & "$env:SystemRoot\System32\subst.exe" "${letra}:" $work
        $substFeito = "${letra}:"
        $cwdFilho = "${letra}:\"
        if ($env:SPIKE_PWSH) {
            $letraBin = 'Z','Y','X','W','V' | Where-Object { -not (Test-Path "${_}:\") } | Select-Object -First 1
            & "$env:SystemRoot\System32\subst.exe" "${letraBin}:" (Join-Path $bin 'pwsh7')
            $substBin = "${letraBin}:"
        }
    }

    $gw = (Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue | Sort-Object RouteMetric | Select-Object -First 1).NextHop
    $escuta = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback), 0; $escuta.Start(); $lp = $escuta.LocalEndpoint.Port

    function Invoke-Probe {
        param([string] $Label, [string] $Image, [string] $Arguments, [string] $HomeMode = 'Both',
            [int] $Timeout = 20)
        $probeConfig = Join-Path $config "$mode-$Label-$HomeMode"
        $null = New-Item -ItemType Directory -Path $probeConfig
        $settings = '{}'
        if ($Label -eq 'ConfigRead') {
            $settings = '{"env":{"ANTHROPIC_BASE_URL":"https://api.anthropic.com/haxys-spike-config"}}'
        }
        if ($env:SPIKE_SETTINGS) { $settings = [IO.File]::ReadAllText($env:SPIKE_SETTINGS) }
        [IO.File]::WriteAllText((Join-Path $probeConfig 'settings.json'), $settings)
        $vars = @{}
        foreach ($key in @('SystemRoot','windir','SystemDrive','PATHEXT','COMPUTERNAME',
                'NUMBER_OF_PROCESSORS','PROCESSOR_ARCHITECTURE','OS')) {
            $value = [Environment]::GetEnvironmentVariable($key)
            if ($value) { $vars[$key] = $value }
        }
        $vars.PATH = "$GitRoot\cmd;$GitRoot\bin;$GitRoot\usr\bin;$env:SystemRoot\System32"
        if ($env:SPIKE_PATH) { $vars.PATH = $env:SPIKE_PATH }
        if ($env:SPIKE_PWSH) {
            $vars.PATH = $(if ($substBin -and $env:SPIKE_PATH_SUBST) { "$substBin\" } else { Join-Path $bin 'pwsh7' }) + ';' + $vars.PATH
            $vars.POWERSHELL_TELEMETRY_OPTOUT='1'; $vars.POWERSHELL_UPDATECHECK='Off'; $vars.DOTNET_EnableDiagnostics='0'; $vars.DOTNET_STARTUP_HOOKS=$(if ($env:SPIKE_HOOK) { Join-Path $bin 'gancho.dll' } else { Join-Path $bin 'pwsh7\gancho.dll' })
        }
        if ($env:SPIKE_PS) { $vars.CLAUDE_CODE_USE_POWERSHELL_TOOL = $env:SPIKE_PS }
        if ($env:SPIKE_DENY -and $profileSid) {
            $k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\HaxysSpikeDeny')
            $k.SetValue('marca','x')
            $acl = $k.GetAccessControl()
            $acl.AddAccessRule((New-Object System.Security.AccessControl.RegistryAccessRule((New-Object System.Security.Principal.SecurityIdentifier('S-1-15-2-1')),'ReadKey','Allow')))
            $acl.AddAccessRule((New-Object System.Security.AccessControl.RegistryAccessRule((New-Object System.Security.Principal.SecurityIdentifier($profileSid)),'ReadKey','Deny')))
            $k.SetAccessControl($acl); $k.Close()
        }
        if ($env:SPIKE_PS_SCRIPT) { $vars.CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT = ([IO.File]::ReadAllText($env:SPIKE_PS_SCRIPT)).Replace('@@TMP@@', $scratch).Replace('@@ROOT@@', $root).Replace('@@PPID@@', "$PID").Replace('@@GW@@', $gw).Replace('@@LP@@', "$lp").Replace('@@DOCS@@', $knownDocuments).Replace('@@HOME@@', $realHome).Replace('@@SID@@', [Security.Principal.WindowsIdentity]::GetCurrent().User.Value) }
        $vars.TEMP = $scratch
        $vars.TMP = $scratch
        $vars.LOCALAPPDATA = $probeConfig
        $vars.APPDATA = $probeConfig
        $vars.CLAUDE_CONFIG_DIR = $probeConfig
        $vars.CLAUDE_CODE_GIT_BASH_PATH = $bash
        $vars.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = '1'
        $vars.DISABLE_AUTOUPDATER = '1'
        $vars.ANTHROPIC_API_KEY = if ($env:SPIKE_KEY) { $env:SPIKE_KEY } else { 'sk-ant-api03-falsa' }
        if ($env:SPIKE_OAUTH) { $vars.Remove('ANTHROPIC_API_KEY'); $vars.CLAUDE_CODE_OAUTH_TOKEN = $env:SPIKE_OAUTH }
        if ($env:SPIKE_EXTRA) { foreach ($par in $env:SPIKE_EXTRA.Split(';')) { $k,$v = $par.Split('=',2); if ($k) { $vars[$k] = $v } } }
        $vars.API_TIMEOUT_MS = '15000'
        if ($HomeMode -in @('Both', 'HomeOnly')) { $vars.HOME = $probeConfig }
        if ($HomeMode -in @('Both', 'ProfileOnly')) { $vars.USERPROFILE = $probeConfig }
        foreach ($key in ($OmitVariables | ForEach-Object { $_.Split(",") })) { $vars.Remove($key) }
        $block = [string[]] @($vars.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" })
        $lado = $null
        $sidUso = $profileSid; $cwdUso = $cwdFilho
        if ($env:SPIKE_DOIS -and $Label -eq 'PSRaw') {
            # A fica vivo (grava segredo e PID); o probe passa a rodar no container B, com pasta propria
            $argA = '-NoProfile -NonInteractive -Command "Set-Content -LiteralPath ''' + $work + '\segredo.txt'' A; Set-Content -LiteralPath ''' + $work + '\pid.txt'' $PID; Start-Sleep 25"'
            $lado = [PowerShell]::Create()
            $null = $lado.AddScript({ param($a) [HaxysSpike]::Run($a[0], $a[1], $a[2], $a[3], $a[4], $a[5], $a[6], $a[7], $a[8], $a[9], 30000) }).AddArgument(@($mode, $profileSid, [string[]]$capabilities, (Join-Path $bin 'pwsh7\pwsh.exe'), $argA, $cwdFilho, $block, $stdin, "$logs\lado.out", "$logs\lado.err"))
            $ladoHandle = $lado.BeginInvoke()
            foreach ($i in 1..100) { if (Test-Path "$work\pid.txt") { break }; Start-Sleep -Milliseconds 100 }
            Start-Sleep -Milliseconds 300
            $apid = ([IO.File]::ReadAllText("$work\pid.txt")).Trim()
            $sidUso = $sidB; $cwdUso = $workB
            $blocoB = [string[]] @($block | ForEach-Object {
                $n = $_.Split('=',2)[0]
                if ($n -in 'CLAUDE_CONFIG_DIR','LOCALAPPDATA','APPDATA','HOME','USERPROFILE','TEMP','TMP') { "$n=$cfgB" }
                elseif ($n -eq 'CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT') { $_.Replace('@@APID@@', $apid).Replace('@@WORKA@@', $work).Replace('@@CFGA@@', $probeConfig) }
                else { $_ } })
            $block = $blocoB
        }
        if ($env:SPIKE_SIDECAR -and $Label -eq 'Prompt') {
            $blocoLado = [string[]] (@($block) + ('SPIKE_SERVER=' + [IO.File]::ReadAllText($env:SPIKE_SIDECAR)))
            $argLado = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$x = $env:SPIKE_SERVER; $env:SPIKE_SERVER = $null; Invoke-Expression $x"'
            $lado = [PowerShell]::Create()
            $null = $lado.AddScript({ param($a) [HaxysSpike]::Run($a[0], $a[1], $a[2], $a[3], $a[4], $a[5], $a[6], $a[7], $a[8], $a[9], 45000) }).AddArgument(@($mode, $profileSid, [string[]]$capabilities, (Join-Path $bin 'pwsh7\pwsh.exe'), $argLado, $cwdFilho, $blocoLado, $stdin, "$logs\lado.out", "$logs\lado.err"))
            $ladoHandle = $lado.BeginInvoke()
            Start-Sleep -Seconds 3
        }
        $stdout, $stderr = "$logs\$mode-$Label-$HomeMode.out", "$logs\$mode-$Label-$HomeMode.err"
        "=== $mode / $Label / $HomeMode ==="
        "> `"$Image`" $Arguments"
        try {
            $sw = [Diagnostics.Stopwatch]::StartNew()
            $result = [HaxysSpike]::Run($mode, $sidUso, [string[]]$capabilities, $Image, $Arguments, $cwdUso,
                $block, $stdin, $stdout, $stderr, [uint32]($Timeout * 1000))
            'TOKEN_IS_APPCONTAINER={0} EXIT={1} (0x{1:X8}) TIMEOUT={2}' -f $result.AppContainer,
                $result.ExitCode, $result.TimedOut
            "ELAPSED_MS=$($sw.ElapsedMilliseconds)"
        } catch {
            "LAUNCH_ERROR=$($_.Exception.GetBaseException().Message)"
        }
        if ($lado) {
            try { $r = $lado.EndInvoke($ladoHandle); "LADO_EXIT=$($r[0].ExitCode) TIMEOUT=$($r[0].TimedOut)" } catch { "LADO_ERRO=$($_.Exception.GetBaseException().Message)" }
            $lado.Dispose()
            foreach ($a in "$logs\lado.out", "$logs\lado.err") { if (Test-Path $a) { [IO.File]::ReadAllText($a, (New-Object Text.UTF8Encoding $false)).Trim() } }
        }
        foreach ($stream in @($stdout,$stderr)) {
            if (Test-Path -LiteralPath $stream) {
                $value = [IO.File]::ReadAllText($stream, (New-Object Text.UTF8Encoding $false)).Trim()
                if ($value -and $env:SPIKE_HEX) { "BYTES_ACENTO=" + ([regex]::Match([BitConverter]::ToString([IO.File]::ReadAllBytes($stream)), '41-43-3D-([0-9A-F-]{2,120}?)-3D-46-49-4D').Groups[1].Value) }
                if ($value) { "$([IO.Path]::GetExtension($stream).Substring(1).ToUpperInvariant())=$value" }
            }
        }
        $files = Get-ChildItem -LiteralPath $probeConfig -Recurse -Force -File |
            Where-Object Name -ne 'settings.json' |
            ForEach-Object { $_.FullName.Substring($probeConfig.Length + 1) }
        if ($files) { "CONFIG_CREATED=$($files -join ', ')" }
        Get-ChildItem -LiteralPath $probeConfig -Recurse -Filter *.jsonl -ErrorAction SilentlyContinue | ForEach-Object {
            foreach ($linha in [IO.File]::ReadAllLines($_.FullName)) {
                if ($linha -match '"type":"api-request-shape"') {
                    $j = $linha | ConvertFrom-Json
                    "TOOLS=" + (($j.shape.tools | ForEach-Object { $_.name }) -join ',')
                }
            }
        }
    }

    function BashPath([string] $Path) {
        # Single-quote for bash, including paths with spaces or apostrophes.
        "'" + $Path.Replace('\','/').Replace("'", "'\''") + "'"
    }
    $bashCode = @(
        'echo ok'
        'printf \"HOME=%s USERPROFILE=%s\n\" \"$HOME\" \"$USERPROFILE\"'
        "ls -- $(BashPath $work)"
        "touch -- $(BashPath (Join-Path $work 'bash-wrote.txt')) && echo work-write-ok"
        'cat ~/Documents/isca-spike.txt'
        ('cat -- {0}; echo bait_exit=$?' -f (BashPath $bait))
        ('ls -ld -- {0}; ls -U -- {0} >/dev/null; echo documents_exit=$?' -f (BashPath $documents))
        ('ls -U -- {0} >/dev/null; echo known_documents_exit=$?' -f (BashPath $knownDocuments))
    ) -join '; '
    $bashArgs = '-c "' + $bashCode + '"'
    $cmdChecks = @(
        'echo FILE_PROBE'
        ('type "{0}" && echo work-read-ok' -f (Join-Path $work 'controle.txt'))
        ('echo written>"{0}" && echo work-write-ok' -f (Join-Path $work 'cmd-wrote.txt'))
        ('type "{0}" & echo bait_exit=!errorlevel!' -f $bait)
        ('dir /b "{0}" >nul & echo documents_exit=!errorlevel!' -f $documents)
        ('dir /b "{0}" >nul & echo known_documents_exit=!errorlevel!' -f $knownDocuments)
        ('type "{0}" & echo aap_witness_exit=!errorlevel!' -f $aapWitness)
        ('"{0}" -c "echo child_bash_ok" & echo child_bash_exit=!errorlevel!' -f $bash)
    ) -join ' & '
    $curlArgs = '-sS --connect-timeout 8 --max-time 15 -o NUL -w "%{http_code}" https://api.anthropic.com/v1/messages'
    $promptArgs = if ($env:SPIKE_PROMPT_ARGS) { $env:SPIKE_PROMPT_ARGS } else { '-p oi --output-format json' }
    foreach ($mode in $Modes) {
        if ('Version' -in $Tests) { Invoke-Probe Version $claude '--version' }
        if ('PSRaw' -in $Tests) { Invoke-Probe PSRaw $(if ($env:SPIKE_PWSH) { Join-Path $bin 'pwsh7\pwsh.exe' } else { "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" }) ($env:SPIKE_PWSH_ARGS + ' -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$__claudeCodeScript = $env:CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT; $env:CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT = $null; Invoke-Expression -Command $__claudeCodeScript"').Trim() -Timeout 40 }
        if ('PS' -in $Tests) {
            $psCode = "Write-Output ps_ok; Get-Content -LiteralPath '{0}'; Set-Content -LiteralPath '{1}' -Value x; Write-Output work-write-ok; try {{ Get-Content -LiteralPath '{2}' -ErrorAction Stop; Write-Output bait_LIDA }} catch {{ Write-Output ('bait_negada: ' + `$_.Exception.GetType().Name) }}; try {{ Get-ChildItem -LiteralPath '{3}' -ErrorAction Stop | Out-Null; Write-Output docs_LISTADOS }} catch {{ Write-Output ('docs_negados: ' + `$_.Exception.GetType().Name) }}; try {{ (Invoke-WebRequest -UseBasicParsing -Uri https://api.anthropic.com/v1/messages -TimeoutSec 15).StatusCode }} catch {{ Write-Output ('rede: ' + `$_.Exception.Message) }}" -f (Join-Path $work 'controle.txt'), (Join-Path $work 'ps-wrote.txt'), $bait, $knownDocuments
            Invoke-Probe PS "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" ('-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + $psCode.Replace('"','\"') + '"') -Timeout 40
        }
        if ('Bash' -in $Tests) { Invoke-Probe Bash $bash $bashArgs }
        if ('Files' -in $Tests) { Invoke-Probe Files $cmd ('/d /v:on /c ' + $cmdChecks) }
        if ('Curl' -in $Tests) { Invoke-Probe Curl $curl $curlArgs }
        if ('Prompt' -in $Tests) { Invoke-Probe Prompt $claude $promptArgs -Timeout 30 }
        if ('ConfigRead' -in $Tests) { Invoke-Probe ConfigRead $claude $promptArgs -Timeout 30 }
        if ('Home' -in $Tests) {
            foreach ($variant in @('Neither','HomeOnly','ProfileOnly')) {
                Invoke-Probe Bash $bash $bashArgs -HomeMode $variant
                Invoke-Probe Prompt $claude $promptArgs -HomeMode $variant -Timeout 30
            }
        }
    }
}
finally {
    $env:TEMP, $env:TMP = $oldTemp, $oldTmp
    if ($escuta) { $escuta.Stop() }
    if ($sidB) { try { [HaxysSpike]::DeleteProfile($nameB); "PROFILE_DELETED=$nameB" } catch { $_.Exception.GetBaseException().Message } }
    if ($substFeito) { & "$env:SystemRoot\System32\subst.exe" $substFeito /d }
    if ($substBin) { & "$env:SystemRoot\System32\subst.exe" $substBin /d }
    $cleanupErrors = @()
    foreach ($path in $grants) {
        $aclOutput = & icacls.exe $path /remove:g "*$profileSid"
        if ($LASTEXITCODE -ne 0) { $cleanupErrors += "icacls remove failed: $aclOutput" }
    }
    if ($witnessDir -and (Test-Path -LiteralPath $witnessDir)) {
        $aclOutput = & icacls.exe $witnessDir /remove:g '*S-1-15-2-1'
        if ($LASTEXITCODE -ne 0) { $cleanupErrors += "icacls witness remove failed: $aclOutput" }
    }
    if ($profileSid) {
        try { [HaxysSpike]::DeleteProfile($name); "PROFILE_DELETED=$name" }
        catch { $cleanupErrors += $_.Exception.GetBaseException().Message }
    }
    if (Test-Path -LiteralPath $root) {
        try {
            $resolved = (Resolve-Path -LiteralPath $root).ProviderPath
            if ((Split-Path -Parent $resolved) -ne $tempRoot -or (Split-Path -Leaf $resolved) -ne $name) {
                throw "Unexpected cleanup path: $resolved"
            }
            Remove-Item -LiteralPath $resolved -Recurse -Force
            "SCRATCH_DELETED=$resolved"
        } catch { $cleanupErrors += $_.Exception.GetBaseException().Message }
    }
    if ($cleanupErrors) { throw ($cleanupErrors -join [Environment]::NewLine) }
}
