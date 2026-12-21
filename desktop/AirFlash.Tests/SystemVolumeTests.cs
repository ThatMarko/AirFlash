using AirFlash.Core;
using Xunit;
namespace AirFlash.Tests;

public sealed class SystemVolumeTests
{
    private static readonly DeviceVolumeState Ready50 = new(Actual: 50, Available: true, Status: "confirmed");

    [Theory]
    [InlineData(0f, 0)]
    [InlineData(1f, 100)]
    [InlineData(0.425f, 43)]
    [InlineData(0.004f, 0)]
    [InlineData(1.5f, 100)]
    [InlineData(-0.2f, 0)]
    [InlineData(float.NaN, 0)]
    public void ScalarMapsToWholePercent(float scalar, int expected) => Assert.Equal(expected, SystemVolume.FromScalar(scalar));

    [Fact]
    public void SingleReceiverFollowsWhenVolumeIsAvailable()
    {
        var snapshot = new SessionSnapshot(PlaybackState.Streaming, new Receiver("stereo:a", "Bedroom", ""), DeviceVolume: Ready50);
        Assert.Equal(new[] { "stereo:a" }, SystemVolume.Targets(snapshot, 30));
        Assert.Empty(SystemVolume.Targets(snapshot, 50));
        Assert.True(SystemVolume.Ready(snapshot));
    }

    [Fact]
    public void NothingFollowsBeforeVolumeIsAvailableOrOutsideStreaming()
    {
        var receiver = new Receiver("a", "Kitchen", "");
        Assert.Empty(SystemVolume.Targets(new SessionSnapshot(PlaybackState.Streaming, receiver, DeviceVolume: new()), 30));
        Assert.Empty(SystemVolume.Targets(new SessionSnapshot(PlaybackState.Connecting, receiver, DeviceVolume: Ready50), 30));
        Assert.Empty(SystemVolume.Targets(new SessionSnapshot(PlaybackState.Idle), 30));
        Assert.False(SystemVolume.Ready(new SessionSnapshot(PlaybackState.Streaming, receiver, DeviceVolume: new())));
        Assert.True(SystemVolume.Ready(new SessionSnapshot(PlaybackState.Standby, receiver, DeviceVolume: Ready50)));
    }

    [Fact]
    public void SoftwareGroupMembersAllFollowTheSameLevel()
    {
        var group = new Receiver("software:x", "Pair", "")
        {
            IsSoftwareGroup = true,
            Members = [new("left", "Left", "192.0.2.1"), new("right", "Right", "192.0.2.2")]
        };
        var members = new Dictionary<string, DeviceVolumeState>
        {
            ["left"] = Ready50,
            ["retired"] = Ready50
        };
        var snapshot = new SessionSnapshot(PlaybackState.Streaming, group, MemberVolumes: members);
        Assert.False(SystemVolume.Ready(snapshot));
        Assert.Equal(new[] { "left" }, SystemVolume.Targets(snapshot, 30));
        members["right"] = new();
        Assert.False(SystemVolume.Ready(snapshot));
        members["right"] = new(Actual: 30, Available: true, Status: "confirmed");
        Assert.Equal(new[] { "left" }, SystemVolume.Targets(snapshot, 30));
        Assert.Equal(new[] { "left", "right" }, SystemVolume.Targets(snapshot, 80).Order());
        Assert.True(SystemVolume.Ready(snapshot));
        Assert.False(SystemVolume.Ready(snapshot with { Receiver = group with { Members = [] } }));
    }

    [Fact]
    public void MultiRoomUsesTheNativePairVolumeInsteadOfItsPhysicalChannels()
    {
        var pair = new Receiver("stereo:x", "Pair", "")
        {
            Members = [new("a", "Left", "192.0.2.1"), new("b", "Right", "192.0.2.2")]
        };
        var rooms = new Receiver("software:x", "Rooms", "")
        {
            IsSoftwareGroup = true, GroupMode = "multi_room",
            Members = [pair, new("c", "Room", "192.0.2.3")]
        };
        var volumes = new Dictionary<string, DeviceVolumeState> { ["c"] = Ready50 };
        var snapshot = new SessionSnapshot(PlaybackState.Standby, rooms, MemberVolumes: volumes);
        Assert.False(SystemVolume.Ready(snapshot));
        volumes[pair.Id] = Ready50;
        Assert.True(SystemVolume.Ready(snapshot));
        Assert.Equal(new[] { pair.Id, "c" }, SystemVolume.Targets(snapshot, 25));
    }

    [Fact]
    public void SettingSurvivesCopyAndCloneAndDefaultsOff()
    {
        Assert.False(new AppSettings().FollowSystemVolume);
        var settings = new AppSettings { FollowSystemVolume = true };
        Assert.True(settings.Clone().FollowSystemVolume);
        var copy = new AppSettings(); copy.CopyFrom(settings);
        Assert.True(copy.FollowSystemVolume);
    }
}
