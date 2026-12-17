using System.Windows;
using System.Windows.Controls;
using System.Windows.Data;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Threading;
using AirFlash.App.Services;
using AirFlash.App.ViewModels;
using AirFlash.Core;
namespace AirFlash.App.Ui;

public partial class SettingsWindow : Window
{
    public SettingsViewModel ViewModel { get; }
    private readonly Dictionary<ValidationError, DependencyObject> _errors = [];
    private readonly Dictionary<int, FrameworkElement> _pages = [];
    private bool _pruneScheduled;
    public SettingsWindow(AppViewModel app) : this(app, null) { }

    internal SettingsWindow(AppViewModel app, Action<string>? diagnosticsWriter)
    {
        InitializeComponent(); ViewModel = new(app, diagnosticsWriter); DataContext = ViewModel;
        AddHandler(FrameworkElement.UnloadedEvent, new RoutedEventHandler(OnElementUnloaded), true);
        ViewModel.Receivers.CollectionChanged += (_, _) => ScheduleValidationPrune();
        ViewModel.Groups.CollectionChanged += (_, _) => ScheduleValidationPrune();
        ViewModel.ConfirmReset = () => MessageBox.Show(this, L.Get("All settings and receiver pairing will be deleted, and AirFlash will restart. Continue?"), L.Get("Reset and restart"), MessageBoxButton.YesNo, MessageBoxImage.Warning, MessageBoxResult.No) == MessageBoxResult.Yes;
        WindowThemeService.Track(this);
        AppIconService.Track(this);
        ViewModel.CloseRequested += _ => Close();
        ViewModel.AddReceiverRequested += () => { var dialog = new ManualReceiverDialog { Owner = this }; if (dialog.ShowDialog() == true) ViewModel.AddManual(dialog.DeviceName, dialog.Host, dialog.Port); };
        ViewModel.PairRequested += async receiver =>
        {
            try { await app.PairAsync(receiver, (member, token) => PinDialog.RequestAsync(this, member, token)); }
            catch (Exception error) { app.ShowError(error); }
        };
        ViewModel.PropertyChanged += (_, args) => { if (args.PropertyName == nameof(SettingsViewModel.SelectedPage)) ShowPage(); };
        IsVisibleChanged += (_, _) => UpdatePageVisibility();
        Closing += (_, args) => { if (ViewModel.IsApplying) args.Cancel = true; };
        Closed += (_, _) => { foreach (var panel in _pages.Values.OfType<SoundGlowPanel>()) panel.Dispose(); app.SetReceiversPageVisible(false); app.SetMonitorVisible(false); ViewModel.Dispose(); };
        ShowPage();
    }
    private void ShowPage()
    {
        var selected = ViewModel.SelectedPage;
        if (!_pages.TryGetValue(selected, out var page))
        {
            page = (FrameworkElement)((DataTemplate)FindResource($"Page{selected}")).LoadContent();
            if (selected != SettingsViewModel.MonitorPage) page.SetBinding(IsEnabledProperty, new Binding(nameof(SettingsViewModel.CanEdit)));
            _pages.Add(selected, page); PageContainer.Children.Add(page);
        }
        foreach (var (index, view) in _pages) view.Visibility = index == selected ? Visibility.Visible : Visibility.Collapsed;
        UpdatePageVisibility();
        PruneDetachedValidationErrors();
        PageScroll.ScrollToTop();
    }
    private void UpdatePageVisibility()
    {
        ViewModel.App.SetMonitorVisible(IsVisible && ViewModel.SelectedPage == SettingsViewModel.MonitorPage);
        ViewModel.App.SetReceiversPageVisible(IsVisible && ViewModel.SelectedPage == SettingsViewModel.ReceiversPage);
    }
    private void OnSourceInitialized(object? sender, EventArgs args)
    {
        NativeWindowPlacement.CenterSettings(this);
    }
    private void OnEqualizerMouseWheel(object sender, MouseWheelEventArgs args)
    {
        // The horizontal band viewer consumes wheel input even with vertical scrolling disabled.
        // Let the page apply WPF's normal wheel behavior, preserving the user's wheel settings.
        args.Handled = true;
        PageScroll.RaiseEvent(new MouseWheelEventArgs(args.MouseDevice, args.Timestamp, args.Delta)
        {
            RoutedEvent = Mouse.MouseWheelEvent
        });
    }
    private void OnCoffeeClick(object sender, RoutedEventArgs args)
    {
        new CoffeeWindow { Owner = this }.ShowDialog();
    }
    private void OnElementUnloaded(object sender, RoutedEventArgs args)
    {
        PruneDetachedValidationErrors();
        ScheduleValidationPrune();
    }
    private void ScheduleValidationPrune()
    {
        if (_pruneScheduled) return;
        _pruneScheduled = true;
        _ = Dispatcher.BeginInvoke(() =>
        {
            _pruneScheduled = false;
            PruneDetachedValidationErrors();
        }, DispatcherPriority.Loaded);
    }
    private void PruneDetachedValidationErrors()
    {
        foreach (var (error, target) in _errors.ToArray())
            if (!IsAttachedValidationTarget(target)) _errors.Remove(error);
        ViewModel.SetValidationErrors(_errors.Count);
    }
    internal bool IsAttachedValidationTarget(DependencyObject target)
    {
        if (target is not FrameworkElement element) return false;
        for (DependencyObject? current = element; current is not null; current = VisualTreeHelper.GetParent(current))
            if (ReferenceEquals(current, PageContainer)) return true;
        for (DependencyObject? current = element; current is not null; current = LogicalTreeHelper.GetParent(current))
            if (ReferenceEquals(current, PageContainer)) return true;
        return false;
    }
    private void OnValidationError(object sender, ValidationErrorEventArgs args)
    {
        if (args.Action == ValidationErrorEventAction.Added)
            _errors[args.Error] = args.OriginalSource as DependencyObject
                ?? (args.Error.BindingInError as BindingExpressionBase)?.Target as DependencyObject
                ?? sender as DependencyObject
                ?? this;
        else _errors.Remove(args.Error);
        PruneDetachedValidationErrors();
    }
}
