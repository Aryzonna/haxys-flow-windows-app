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

  [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] static extern IntPtr GetModuleHandleW(string n);
  [DllImport("kernel32.dll", CharSet=CharSet.Ansi)] static extern IntPtr GetProcAddress(IntPtr m, string n);
  [DllImport("kernel32.dll")] static extern int VirtualProtect(IntPtr p, IntPtr n, uint novo, out uint velho);

  static unsafe delegate* unmanaged<char*, int, uint*, int> atributosReais;

  // Raiz de disco ("C:\" ou "\\?\C:\") com acesso negado: responde "e uma pasta", sem data nem tamanho. O resto passa direto.
  [UnmanagedCallersOnly]
  static unsafe int Atributos(char* c, int nivel, uint* d) {
    int r = atributosReais(c, nivel, d);
    if (r != 0) return r;
    int e = Marshal.GetLastSystemError();
    if (e == 5 && nivel == 0 && c != null && d != null) {
      char* p = c;
      if (p[0] == '\\' && p[1] == '\\' && p[2] == '?' && p[3] == '\\') p += 4;
      if (char.IsAsciiLetter(p[0]) && p[1] == ':' && p[2] == '\\' && p[3] == '\0') {
        d[0] = 0x10; // FILE_ATTRIBUTE_DIRECTORY
        for (int i = 1; i < 9; i++) d[i] = 0;
        return 1;
      }
    }
    Marshal.SetLastSystemError(e);
    return 0;
  }

  // kernel32!GetFileAttributesExW e so "jmp [slot]" para a kernelbase: troca o slot, neste processo apenas.
  static unsafe void TolerarRaizNegada() {
    byte* f = (byte*)GetProcAddress(GetModuleHandleW("kernel32.dll"), "GetFileAttributesExW");
    if (f == null) throw new Exception("funcao ausente");
    if (f[0] == 0x48) f++;
    if (f[0] != 0xFF || f[1] != 0x25) throw new Exception("formato inesperado");
    IntPtr* slot = (IntPtr*)(f + 6 + *(int*)(f + 2));
    atributosReais = (delegate* unmanaged<char*, int, uint*, int>)*slot;
    delegate* unmanaged<char*, int, uint*, int> novo = &Atributos;
    uint velho;
    if (VirtualProtect((IntPtr)slot, (IntPtr)8, 4, out velho) == 0) throw new Exception("VirtualProtect");
    *slot = (IntPtr)novo;
    VirtualProtect((IntPtr)slot, (IntPtr)8, velho, out velho);
  }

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

    // 6. Remove-Item, Move-Item e Rename-Item leem os atributos de cada pasta do caminho ate a raiz, e "C:\" e negado.
    try { TolerarRaizNegada(); } catch (Exception x) { Console.Error.WriteLine("gancho raiz: " + x.Message); }

    // 7. O AppContainer nao alcanca o servico que consulta revogacao, e o curl.exe desiste (35). Como os navegadores: tolera
    //    a consulta fora do ar; certificado vencido ou falso continua recusado.
    try {
      string rc = Path.Combine(Environment.GetEnvironmentVariable("USERPROFILE") ?? ".", ".curlrc");
      if (!File.Exists(rc)) File.WriteAllText(rc, "ssl-revoke-best-effort\n");
    } catch (Exception x) { Console.Error.WriteLine("gancho curl: " + x.Message); }
  }
}
