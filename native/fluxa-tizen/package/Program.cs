using System;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

internal static class Program
{
    [DllImport("fluxa")]
    private static extern int fluxa_run(int count, string[] args);

    private const int LogPort = 8098;
    private static string log = string.Empty;

    private static int Main(string[] args)
    {
        var directory = Path.GetDirectoryName(typeof(Program).Assembly.Location) ?? ".";
        // <app>/bin/FluxaTv.dll -> <app>/data (the app's data directory). The
        // log starts here, before the native library loads: libfluxa appends
        // to it and serves it at http://<TV>:8098/ (src/lanlog.rs).
        var data = Path.Combine(Path.GetDirectoryName(directory) ?? directory, "data");
        log = Path.Combine(data, "fluxa.log");
        try
        {
            Directory.CreateDirectory(data);
            if (File.Exists(log))
            {
                File.Move(log, Path.Combine(data, "fluxa-previous.log"), true);
            }
            File.WriteAllText(log, string.Empty);
        }
        catch (Exception error)
        {
            Console.Error.WriteLine($"fluxa: log: {error.Message}");
        }
        Boot($"start {DateTime.Now:yyyy-MM-dd HH:mm:ss} | {RuntimeInformation.OSDescription} | " +
             $".NET {Environment.Version} | {RuntimeInformation.ProcessArchitecture} | {directory}");

        try
        {
            var path = Path.Combine(directory, "lib", "libfluxa.so");
            Boot($"loading {path}");
            var library = NativeLibrary.Load(path);
            NativeLibrary.SetDllImportResolver(typeof(Program).Assembly, (name, assembly, searchPath) =>
                name == "fluxa" ? library : IntPtr.Zero);

            var argv = new string[args.Length + 2];
            argv[0] = string.Empty;
            args.CopyTo(argv, 1);
            Boot("fluxa_run");
            var code = fluxa_run(args.Length + 1, argv);
            Boot($"fluxa_run returned {code}");
            return code;
        }
        catch (Exception error)
        {
            Boot($"failed: {error}");
            // libfluxa (and its log server) is not running: serve the log
            // from here for a while so the failure can be read.
            ServeLog(data, TimeSpan.FromMinutes(10));
            return 1;
        }
    }

    private static void Boot(string line)
    {
        try
        {
            File.AppendAllText(log, $"[boot] {line}\n");
        }
        catch
        {
        }
    }

    private static void ServeLog(string data, TimeSpan time)
    {
        TcpListener listener;
        try
        {
            listener = new TcpListener(IPAddress.Any, LogPort);
            listener.Start();
            Boot($"log server (launcher) on port {LogPort}");
        }
        catch (Exception error)
        {
            Boot($"log server (launcher): {error.Message}");
            return;
        }
        var end = DateTime.UtcNow + time;
        while (DateTime.UtcNow < end)
        {
            if (!listener.Pending())
            {
                Thread.Sleep(100);
                continue;
            }
            try
            {
                using (var client = listener.AcceptTcpClient())
                using (var stream = client.GetStream())
                {
                    var buffer = new byte[2048];
                    var read = stream.Read(buffer, 0, buffer.Length);
                    var request = Encoding.ASCII.GetString(buffer, 0, read);
                    var target = request.Split(' ').Length > 1 ? request.Split(' ')[1] : "/";
                    var download = target.Contains("download");
                    var file = target.StartsWith("/previous") ? "fluxa-previous.log" : "fluxa.log";
                    var body = File.Exists(Path.Combine(data, file))
                        ? File.ReadAllBytes(Path.Combine(data, file))
                        : Encoding.UTF8.GetBytes("(no log)\n");
                    var header = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\n" +
                                 $"Content-Length: {body.Length}\r\nConnection: close\r\n" +
                                 (download ? $"Content-Disposition: attachment; filename=\"{file}.txt\"\r\n" : "") +
                                 "\r\n";
                    var head = Encoding.ASCII.GetBytes(header);
                    stream.Write(head, 0, head.Length);
                    stream.Write(body, 0, body.Length);
                }
            }
            catch
            {
            }
        }
        listener.Stop();
    }
}
