namespace AirFlash.Core;

public static class PasswordInput
{
    public static bool IsValid(string? password) => ReceiverPassword.IsValid(password);
    /// <summary>Characters the PIN/password editor accepts while typing.</summary>
    public static bool IsEditorCharacterAllowed(char value) => !char.IsControl(value) && value is not ('\u2028' or '\u2029');
    /// <summary>Whether a text value can be held by the editor at all.</summary>
    public static bool IsEditorAllowed(string? value) => value is not null && value.All(IsEditorCharacterAllowed);
    /// <summary>Pasted text must satisfy both the editor character set and submission validity.</summary>
    public static bool IsPasteAllowed(string? value) => IsEditorAllowed(value) && ReceiverPassword.IsValid(value);
}
