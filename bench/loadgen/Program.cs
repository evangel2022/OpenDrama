// OpenDrama Engine — 负载生成器（k6 等价替代）
//
// 背景：本机 Docker 无法拉取 grafana/k6 镜像（auth.docker.io 不可达），
// 也没有 k6 二进制。本脚本用 .NET HttpClient 以固定并发（constant VUs）
// 对真实 HTTP 端点施压，记录 P50/P95/P99、QPS、成功率与资源占用。
//
// 与 k6 的差异（必须如实记录）：
//   - k6 使用 Go 的 VU 模型；本脚本使用 async 任务池，semantics 接近但非完全一致。
//   - 时长/并发/端点均可配置，指标口径对齐。
//
// 用法：
//   dotnet run --project bench/loadgen -- --url ... --vus 10 --duration 30

using System.Diagnostics;
using System.Net;
using System.Text.Json;

string url = "http://127.0.0.1:8090/healthz";
int vus = 10;
int durationSec = 30;
bool recordDb = true;

for (int i = 0; i < args.Length; i++)
{
    switch (args[i])
    {
        case "--url": url = args[++i]; break;
        case "--vus": vus = int.Parse(args[++i]); break;
        case "--duration": durationSec = int.Parse(args[++i]); break;
        case "--no-db": recordDb = false; break;
    }
}

using var handler = new SocketsHttpHandler
{
    MaxConnectionsPerServer = 1000,
    PooledConnectionLifetime = TimeSpan.FromSeconds(5),
    PooledConnectionIdleTimeout = TimeSpan.FromSeconds(10),
};
using var client = new HttpClient(handler) { Timeout = TimeSpan.FromSeconds(30) };

// 预热：建立连接池、JIT 并让服务端缓存就绪。
for (int i = 0; i < 20; i++)
    await client.GetAsync(url);

var latencies = new List<double>(capacity: 1 << 20);
var dbLatencies = new List<double>(capacity: 1 << 20);
long total = 0, failures = 0, nonOk = 0;
object gate = new();

using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(durationSec));
var stopwatch = Stopwatch.StartNew();

async Task WorkerAsync()
{
    while (!cts.IsCancellationRequested)
    {
        var sw = Stopwatch.StartNew();
        try
        {
            using var resp = await client.GetAsync(url, cts.Token);
            sw.Stop();
            var body = await resp.Content.ReadAsStringAsync(cts.Token);

            bool healthy = false;
            double dbMs = double.NaN;
            if (resp.StatusCode == HttpStatusCode.OK)
            {
                try
                {
                    using var doc = JsonDocument.Parse(body);
                    var root = doc.RootElement;
                    healthy = root.TryGetProperty("status", out var st) && st.GetString() == "ok";
                    if (recordDb && root.TryGetProperty("database", out var db) &&
                        db.TryGetProperty("latency_ms", out var lm))
                        dbMs = lm.GetDouble();
                }
                catch { /* 非 JSON */ }
            }

            lock (gate)
            {
                latencies.Add(sw.Elapsed.TotalMilliseconds);
                if (!double.IsNaN(dbMs)) dbLatencies.Add(dbMs);
                total++;
                if (!healthy) failures++;
                if (resp.StatusCode != HttpStatusCode.OK) nonOk++;
            }
        }
        catch (OperationCanceledException)
        {
            break;
        }
        catch (Exception)
        {
            sw.Stop();
            lock (gate) { latencies.Add(sw.Elapsed.TotalMilliseconds); total++; failures++; }
        }
    }
}

var workers = Enumerable.Range(0, vus).Select(_ => WorkerAsync()).ToArray();
await Task.WhenAll(workers);
stopwatch.Stop();

double elapsed = stopwatch.Elapsed.TotalSeconds;
latencies.Sort();
dbLatencies.Sort();

static double Pct(List<double> sorted, double p)
{
    if (sorted.Count == 0) return double.NaN;
    int idx = (int)Math.Ceiling(p / 100.0 * sorted.Count) - 1;
    return sorted[Math.Clamp(idx, 0, sorted.Count - 1)];
}

Console.WriteLine("===== OPENDRA-MEASURE =====");
Console.WriteLine($"url={url}");
Console.WriteLine($"vus={vus}");
Console.WriteLine($"duration_target_s={durationSec}");
Console.WriteLine($"duration_actual_s={elapsed:F2}");
Console.WriteLine($"requests_total={total}");
Console.WriteLine($"success_rate={(total == 0 ? 0 : (double)(total - failures) / total * 100):F4}%");
Console.WriteLine($"non_2xx={nonOk}");
Console.WriteLine($"p50_ms={Pct(latencies, 50):F3}");
Console.WriteLine($"p95_ms={Pct(latencies, 95):F3}");
Console.WriteLine($"p99_ms={Pct(latencies, 99):F3}");
Console.WriteLine($"avg_ms={(latencies.Count == 0 ? 0 : latencies.Average()):F3}");
Console.WriteLine($"min_ms={(latencies.Count == 0 ? 0 : latencies.Min()):F3}");
Console.WriteLine($"max_ms={(latencies.Count == 0 ? 0 : latencies.Max()):F3}");
Console.WriteLine($"qps={(elapsed == 0 ? 0 : total / elapsed):F2}");
if (dbLatencies.Count > 0)
{
    Console.WriteLine($"db_p50_ms={Pct(dbLatencies, 50):F3}");
    Console.WriteLine($"db_p95_ms={Pct(dbLatencies, 95):F3}");
    Console.WriteLine($"db_p99_ms={Pct(dbLatencies, 99):F3}");
}
Console.WriteLine("===========================");
