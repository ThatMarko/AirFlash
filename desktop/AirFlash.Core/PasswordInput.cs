namespace AirFlash.Core;

public static class PasswordInput
{
    public static bool IsValid(string? password) => ReceiverPassword.IsValid(password);
}
