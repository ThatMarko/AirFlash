using System.Text.Json;
using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

public sealed class DiagnosticTextTests
{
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
