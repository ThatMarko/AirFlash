using System.Text.Json;
using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

public sealed class DiagnosticTextTests
{
    [Fact]
    public void Protects_complete_secret_values_in_stderr_and_engine_warning_json()
    {
        const string json = """
            {"event":"warning","rows":[{"credentials":{"value":"secret-A"},"api_keys":["secret-B"],
              "status_flags":0,"signals":["FeedbackLost"],"token_count":3}],
             "p\u0061ssword":"secret-C","pin":-1.2e3,"path":"D:/Synthetic Folder/private.log",
             "message":"token='secret-D with spaces' still useful","retries":2}
            """;
        using var original = JsonDocument.Parse(json);
        foreach (var safe in new[] { DiagnosticText.Protect(json), DiagnosticExport.RedactJsonForLog(original.RootElement) })
        {
            using var output = JsonDocument.Parse(safe);
            var root = output.RootElement;
            Assert.Equal("warning", root.GetProperty("event").GetString());
            var row = root.GetProperty("rows")[0];
            Assert.Equal("[redacted]", row.GetProperty("credentials").GetString());
            Assert.Equal("[redacted]", row.GetProperty("api_keys").GetString());
            Assert.Equal(0, row.GetProperty("status_flags").GetInt32());
            Assert.Equal("FeedbackLost", row.GetProperty("signals")[0].GetString());
            Assert.Equal(3, row.GetProperty("token_count").GetInt32());
            Assert.Equal("[redacted]", root.GetProperty("password").GetString());
            Assert.Equal("[redacted]", root.GetProperty("pin").GetString());
            Assert.Equal("[user-path]", root.GetProperty("path").GetString());
            Assert.Contains("still useful", root.GetProperty("message").GetString());
            Assert.Equal(2, root.GetProperty("retries").GetInt32());
            Assert.DoesNotContain("secret-", safe);
            Assert.DoesNotContain("with spaces", safe);
        }
    }

    [Theory]
    [InlineData("{\"password\":\"synthetic secret")]
    [InlineData("native error: password='synthetic secret")]
    [InlineData("{\"credentials\":[\"synthetic secret\"")]
    [InlineData("{\"credentials\":{\n\"value\":\"synthetic secret\"")]
    [InlineData("{\"p\\u0061ssword\":\"synthetic secret")]
    [InlineData("[null,{\"p\\u0061ssword\":\"synthetic secret")]
    [InlineData("{\"text\":\"\\uD800\",\"credentials\":\"synthetic secret\"}")]
    public void Truncated_stderr_does_not_reveal_a_partially_read_secret(string input)
    {
        var safe = DiagnosticText.Protect(input);
        Assert.DoesNotContain("synthetic", safe);
        Assert.Contains("[redacted]", safe);
    }

    [Fact]
    public void Invalid_utf16_in_a_log_event_returns_valid_redacted_json()
    {
        using var json = JsonDocument.Parse("{\"host\":\"\\uD800\"}");
        using var safe = JsonDocument.Parse(DiagnosticExport.RedactJsonForLog(json.RootElement));
        Assert.Equal("[redacted]", safe.RootElement.GetString());
    }

    [Fact]
    public void Json_paths_with_spaces_do_not_leave_the_final_component()
    {
        var input = JsonSerializer.Serialize(new { path = @"\\server\some folder\private.log", clean = "keep" });
        using var safe = JsonDocument.Parse(DiagnosticText.Protect(input));
        Assert.Equal("[user-path]", safe.RootElement.GetProperty("path").GetString());
        Assert.Equal("keep", safe.RootElement.GetProperty("clean").GetString());
        Assert.Equal("[INFO] connected", DiagnosticText.Protect("[INFO] connected"));
    }

    [Fact]
    public void ProtectsJsonSecretsAndEscapedPathsWithoutCorruptingJson()
    {
        var json = JsonSerializer.Serialize(new { pin = 123456, private_key = "secret-material", password = "p\"ass", path = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), clean = "startup failed" });
        using var value = JsonDocument.Parse(DiagnosticText.Protect(json));
        foreach (var label in new[] { "pin", "private_key", "password" }) Assert.Equal("[redacted]", value.RootElement.GetProperty(label).GetString());
        Assert.Equal("[user-path]", value.RootElement.GetProperty("path").GetString());
        Assert.Equal("startup failed", value.RootElement.GetProperty("clean").GetString());
    }

    [Fact]
    public void ProtectsLabelledStderr()
    {
        var safe = DiagnosticText.Protect("startup error pin=123456 public_key=abc password=\"secret value\"");
        Assert.DoesNotContain("123456", safe); Assert.DoesNotContain("abc", safe); Assert.DoesNotContain("secret value", safe);
        Assert.Contains("startup error", safe);
    }

    [Fact]
    public void ProtectsCompoundSecretsHeadersAndGenericPaths()
    {
        const string source = "{\"access_token\":\"SECRET1\",\"pairing_code\":1234,\"client_secret\":\"SECRET2\"} "
            + "apiKey=SECRET3 pwd=SECRET4 passcode=SECRET5 Authorization: Bearer SECRET6 Cookie: sid=SECRET7; theme=dark\n"
            + "\"D:\\Profiles\\Alice\\private.txt\" /srv/private/log.txt";
        var safe = DiagnosticText.Protect(source);
        foreach (var secret in new[] { "SECRET1", "1234", "SECRET2", "SECRET3", "SECRET4", "SECRET5", "SECRET6", "SECRET7", "Alice", "/srv/private" })
            Assert.DoesNotContain(secret, safe);
        Assert.Contains("[user-path]", safe);
        Assert.Contains("[redacted]", safe);
    }

    [Fact]
    public void ProtectLeavesJsonValidForEmbeddedHeadersAndLabels()
    {
        var json = JsonSerializer.Serialize(new { message = "prefix Authorization: Bearer SECRET1 token=SECRET2", clean = "ok" });
        var safe = DiagnosticText.Protect(json);
        using var value = JsonDocument.Parse(safe);
        var message = value.RootElement.GetProperty("message").GetString();
        Assert.Equal("ok", value.RootElement.GetProperty("clean").GetString());
        Assert.NotNull(message);
        Assert.DoesNotContain("SECRET1", message);
        Assert.DoesNotContain("SECRET2", message);
    }

    [Fact]
    public void ProtectLeavesJsonValidForCompoundKeys()
    {
        var safe = DiagnosticText.Protect("{\"access_token\":\"SECRET\",\"clean\":\"ok\"}");
        using var value = JsonDocument.Parse(safe);
        Assert.Equal("[redacted]", value.RootElement.GetProperty("access_token").GetString());
        Assert.Equal("ok", value.RootElement.GetProperty("clean").GetString());
    }
}
