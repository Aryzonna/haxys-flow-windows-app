// Startup hook (.NET, DOTNET_STARTUP_HOOKS) do PowerShell 7.6.11 portatil dentro de AppContainer com token fraco
// (SID do usuario deny-only). Ajuste de COMPATIBILIDADE, nao barreira: quem nega o HKCU real e o token.
// Sem namespace; a classe tem de se chamar StartupHook. Compilar: dotnet build -c Release (net8.0, carrega no .NET 10).
using System;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;

internal class StartupHook {
  [DllImport("advapi32.dll", CharSet=CharSet.Unicode)] static extern int RegLoadAppKeyW(string f, out IntPtr k, uint access, uint opt, uint res);
  [DllImport("advapi32.dll", CharSet=CharSet.Unicode)] static extern int RegOpenKeyExW(IntPtr h, string s, uint o, uint a, out IntPtr k);
  [DllImport("advapi32.dll")] static extern int RegOverridePredefKey(IntPtr h, IntPtr k);

  public static void Initialize() {
    // 1. HKCU deste processo = colmeia privada vazia na pasta de config (senao SecurityException na leitura de politica).
    //    Reserva: chave neutra de HKLM, so leitura.
    IntPtr k;
    int e = RegLoadAppKeyW(Path.Combine(Environment.GetEnvironmentVariable("CLAUDE_CONFIG_DIR") ?? ".", "hkcu.dat"), out k, 0xF003F, 0, 0);
    if (e != 0) e = RegOpenKeyExW(new IntPtr(unchecked((int)0x80000002)), "SOFTWARE\\Microsoft\\Windows NT", 0, 0x20019, out k);
    if (e == 0) e = RegOverridePredefKey(new IntPtr(unchecked((int)0x80000001)), k);
    if (e != 0) Console.Error.WriteLine("gancho hkcu: erro " + e);

    // 2. Documentos vem E_ACCESSDENIED; so PSModulePath VAZIO evita NullReference em ModuleIntrinsics.UpdatePath.
    Environment.SetEnvironmentVariable("PSModulePath", "");

    // 3. O Windows redireciona TEMP para %LOCALAPPDATA%\Packages\<nome>\AC\Temp, que pode nao existir.
    try { Directory.CreateDirectory(Path.GetTempPath()); } catch (Exception x) { Console.Error.WriteLine("gancho temp: " + x.Message); }

    // 4. Saida redirecionada em UTF-8.
    try { Console.OutputEncoding = new UTF8Encoding(false); } catch (Exception x) { Console.Error.WriteLine("gancho utf8: " + x.Message); }

    // 5. STA cai no token fraco (a espera COM falha) e o claude nao passa -MTA: o PowerShell passa a achar que nao ha STA.
    //    Depende de campo interno: fixar a versao do pwsh e testar a cada atualizacao.
    try {
      var plat = Assembly.Load("System.Management.Automation").GetType("System.Management.Automation.Platform", true);
      var lazy = (Lazy<bool>)plat.GetField("_isStaSupported", BindingFlags.NonPublic | BindingFlags.Static).GetValue(null);
      bool ignorado = lazy.Value;
      typeof(Lazy<bool>).GetField("_value", BindingFlags.NonPublic | BindingFlags.Instance).SetValue(lazy, false);
    } catch (Exception x) { Console.Error.WriteLine("gancho mta: " + x.Message); }
  }
}
