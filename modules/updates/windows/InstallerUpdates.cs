// Windows distribution helper. Never take a URL, digest, path, setup flags or
// executable from the browser, a worker, an IPC peer or the local settings.
using Microsoft.Win32;
using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Runtime.Serialization;
using System.Runtime.Serialization.Json;
using System.Security.Cryptography;
#if !LINUX_SETUP
using System.Security.AccessControl;
#endif
using System.Security.Principal;
using System.Text.RegularExpressions;
#if !LINUX_SETUP
using System.Windows.Forms;

[assembly: System.Runtime.Versioning.TargetFramework(".NETFramework,Version=v4.8")]
#endif

namespace Streaming.Distribution {
    internal static class InstallerUpdates {
#if !LINUX_SETUP
        // Product and Version are constants supplied by the distribution build.
        static readonly string Name = Distribution.Product;
        static readonly string Setup = Name + "Setup.exe";
        static readonly string Repo = "Nonary/" + Name;
        static readonly string Key = @"HKEY_CURRENT_USER\Software\Nonary\" + Name + @"\Installer";
        static readonly Version Current = new Version(Distribution.Version);
        internal static Offer Select(Release[] releases, string channel) =>
            Select(releases, channel, Repo, Setup, Current);
#endif
        const int Limit = 512 * 1024 * 1024;
        const string Off = "Off", Stable = "Stable", Preview = "Pre-Release";
        internal sealed class Offer {
            internal Version Version;
            internal Asset File;
            internal bool Prerelease;
        }
#pragma warning disable 0649
        [DataContract]
        public sealed class Release {
            [DataMember] public string tag_name;
            [DataMember] public bool draft, prerelease, immutable;
            [DataMember] public Asset[] assets;
        }
        [DataContract]
        public sealed class Asset {
            [DataMember] public string name, digest, state, browser_download_url;
            [DataMember] public long size;
        }
#pragma warning restore 0649
        internal static Offer Select(Release[] releases, string channel, string repo, string setup, Version current) {
            if (channel != Stable && channel != Preview) return null;
            Offer best = null;
            foreach (var release in releases) {
                // A mutable asset or a tag alone is not an unattended upgrade.
                if (release == null || !release.immutable || release.draft || release.assets == null) continue;
                var tag = release.tag_name ?? "";
                var match = Regex.Match(tag, @"\Av?(\d{1,3}\.\d{1,3}\.\d{1,5})(-[a-zA-Z0-9.-]+)?\z");
                if (!match.Success || (channel == Stable && (release.prerelease || match.Groups[2].Success))) continue;
                Version version;
                if (!Version.TryParse(match.Groups[1].Value, out version) || version <= current ||
                    version.Major > 255 || version.Minor > 255 || version.Build > 65535 ||
                    (best != null && version <= best.Version)) continue;
                var files = release.assets.Where(a => a != null && a.name == setup).ToArray();
                if (files.Length != 1) continue;
                var asset = files[0];
                if (asset.state != "uploaded" || asset.size <= 0 || asset.size > Limit ||
                    !Regex.IsMatch(asset.digest ?? "", @"\Asha256:[0-9a-f]{64}\z") ||
                    asset.browser_download_url != "https://github.com/" + repo + "/releases/download/" + tag + "/" + setup) continue;
                best = new Offer {Version = version, File = asset,
                                  Prerelease = release.prerelease || match.Groups[2].Success};
            }
            return best;
        }
        internal static void Copy(Stream input, Stream output, long limit) {
            var bytes = new byte[65536];
            int n;
            while ((n = input.Read(bytes, 0, bytes.Length)) > 0) {
                limit -= n;
                if (limit < 0) throw new InvalidDataException("Release download is larger than expected.");
                output.Write(bytes, 0, n);
            }
        }
        internal static bool Matches(Stream file, Asset asset) {
            file.Position = 0;
            using (var sha = SHA256.Create())
                return file.Length == asset.size && "sha256:" + BitConverter.ToString(sha.ComputeHash(file)).Replace("-", "").ToLowerInvariant() == asset.digest;
        }
#if !LINUX_SETUP
        static HttpWebResponse Get(string url, bool asset) {
            for (int hop = 0; hop < 3; hop++) {
                var request = (HttpWebRequest)WebRequest.Create(url);
                request.UserAgent = Name + "-Installer/" + Current;
                request.AllowAutoRedirect = false;
                request.Timeout = request.ReadWriteTimeout = 30000;
                var response = (HttpWebResponse)request.GetResponse();
                if (response.StatusCode == HttpStatusCode.OK) return response;
                using (response) {
                    Uri next;
                    if (!asset || !Uri.TryCreate(response.Headers["Location"], UriKind.Absolute, out next) ||
                        next.Scheme != "https" || next.Host != "release-assets.githubusercontent.com" ||
                        !next.IsDefaultPort || next.UserInfo.Length != 0) break;
                    url = next.AbsoluteUri;
                }
            }
            throw new IOException("Unexpected release redirect.");
        }
        internal static Offer ReadOffer(Stream input, string channel) {
            using (var data = new MemoryStream()) {
                Copy(input, data, 8 << 20);
                data.Position = 0;
                return Select((Release[])new DataContractJsonSerializer(typeof(Release[])).ReadObject(data), channel);
            }
        }
        internal static Offer Check(string channel) {
            using (var response = Get("https://api.github.com/repos/" + Repo + "/releases?per_page=30", false))
                return ReadOffer(response.GetResponseStream(), channel);
        }
        static string Channel() { return Registry.GetValue(Key, "Channel", Off) as string ?? Off; }
        static bool Trusted(SecurityIdentifier sid) =>
            sid.IsWellKnown(WellKnownSidType.LocalSystemSid) ||
            sid.IsWellKnown(WellKnownSidType.BuiltinAdministratorsSid) ||
            sid.Value == "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

        internal static bool ProtectedCache(DirectoryInfo directory) {
            if ((directory.Attributes & FileAttributes.ReparsePoint) != 0) return false;
            var acl = directory.GetAccessControl();
            if (!Trusted((SecurityIdentifier)acl.GetOwner(typeof(SecurityIdentifier))) ||
                new RawSecurityDescriptor(acl.GetSecurityDescriptorBinaryForm(), 0).DiscretionaryAcl == null)
                return false;
            const FileSystemRights change = FileSystemRights.Write | FileSystemRights.Delete |
                FileSystemRights.DeleteSubdirectoriesAndFiles | FileSystemRights.ChangePermissions |
                FileSystemRights.TakeOwnership;
            foreach (FileSystemAccessRule rule in acl.GetAccessRules(true, true, typeof(SecurityIdentifier))) {
                if (rule.AccessControlType == AccessControlType.Allow && (rule.FileSystemRights & change) != 0 &&
                    (rule.PropagationFlags & PropagationFlags.InheritOnly) == 0 &&
                    !Trusted((SecurityIdentifier)rule.IdentityReference)) return false;
            }
            return true;
        }
        static int Apply(Offer offer, string channel) {
            // Only the installed, elevated helper writes to the protected cache.
            // A second invocation after UAC re-fetches all metadata and checks
            // preferences again. Never elevate a download from a user directory.
            if (!new WindowsPrincipal(WindowsIdentity.GetCurrent()).IsInRole(WindowsBuiltInRole.Administrator)) {
                // The installed image must exit before MSI replaces it. A dispatch
                // is pending, never evidence that Windows installed the update.
                using (var child = Process.Start(new ProcessStartInfo(Application.ExecutablePath, "/upgrade") { Verb = "runas", UseShellExecute = true })) {
                    if (child == null) throw new InvalidOperationException("Elevation did not start.");
                    return Pending;
                }
            }
            string root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), Name + " Setup Cache");
            if (!ProtectedCache(Directory.CreateDirectory(root))) throw new IOException("Invalid setup directory.");
            string pending = Path.Combine(root, Guid.NewGuid().ToString("N") + ".tmp");
            string dest = Path.Combine(root, Setup);
            try {
                using (var response = Get(offer.File.browser_download_url, true))
                using (var file = new FileStream(pending, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None)) {
                    Copy(response.GetResponseStream(), file, offer.File.size);
                    if (!Matches(file, offer.File)) throw new InvalidDataException("The installer did not match the published SHA-256.");
                }
                if (Channel() != channel) return 1602;
                if (File.Exists(dest)) File.Replace(pending, dest, null); else File.Move(pending, dest);
                using (var locked = File.Open(dest, FileMode.Open, FileAccess.Read, FileShare.Read)) {
                    var info = FileVersionInfo.GetVersionInfo(dest);
                    if (!Matches(locked, offer.File) || info.ProductName != Name || info.FileVersion != offer.Version + ".0")
                        throw new InvalidDataException("Wrong installer product or version.");
                }
                // The staged cache copy waits for this process, then runs setup
                // after the installed helper has exited and can be replaced by MSI.
                foreach (var stale in Directory.GetFiles(root, "InstallerRunner-*.exe")) {
                    try {
                        if (File.GetLastWriteTimeUtc(stale) < DateTime.UtcNow.AddDays(-7)) File.Delete(stale);
                    } catch (IOException) {} catch (UnauthorizedAccessException) {}
                }
                string runner = Path.Combine(root, "InstallerRunner-" + Guid.NewGuid().ToString("N") + ".exe");
                File.Copy(Application.ExecutablePath, runner);
                try {
                    Registry.SetValue(Key, "LastSetupExitCode", Pending);
                    using (StartRunner(runner, Process.GetCurrentProcess().Id, offer.File.digest, offer.Version, Process.Start)) {}
                    return Pending;
                } catch {
                    File.Delete(runner);
                    throw;
                }
            } finally { File.Delete(pending); }
        }
        // Setup's own exit code is the result. 3010/1641 mean the files are
        // in place and Windows will restart; every other non-zero code is a
        // failure the helper must not report as success.
        internal static Process StartRunner(string runner, int parentPid, string digest, Version version,
                                             Func<ProcessStartInfo, Process> start) {
            var worker = start(new ProcessStartInfo(runner, "/setup-worker " + parentPid + " " +
                digest.Substring("sha256:".Length) + " " + version) {
                UseShellExecute = false, WorkingDirectory = Path.GetDirectoryName(runner) });
            if (worker == null) throw new InvalidOperationException("The setup runner did not start.");
            return worker;
        }
        internal static bool SetupSucceeded(int code) => code == 0 || code == 3010 || code == 1641;
        internal static string SetupResult(int code) => code == 0 ? "Installation completed." :
            code == 3010 || code == 1641 ? "Installation completed. Restart Windows to finish applying the update." :
            code == 32 ? "Setup deferred the update because " + Name + " is still running. Close it and try again." :
            "Setup failed with exit code " + code + ". Check the setup log for details.";
        internal static int RunSetup(string dest, string root, Func<ProcessStartInfo, Process> start) {
            using (var child = start(new ProcessStartInfo(dest, "/install /quiet") {
                UseShellExecute = false, WorkingDirectory = root })) {
                if (child == null) throw new InvalidOperationException("Setup did not start.");
                child.WaitForExit();
                return child.ExitCode;
            }
        }
        internal static Process WatchParent(int pid) {
            var parent = Process.GetProcessById(pid);
            try {
                // On .NET Framework, WaitForExit alone only borrows a handle for
                // an attached PID. Keep one open before the check so ExitCode
                // remains available even if the launcher exits during the request.
                _ = parent.Handle;
                return parent;
            } catch {
                parent.Dispose();
                throw;
            }
        }
        internal const int Pending = 997; // ERROR_IO_PENDING
        internal static bool SameOffer(Offer current, Version version, string digest) =>
            current != null && current.Version == version && current.File.digest == "sha256:" + digest;

        static int RunWorker(string[] args) {
            int parentPid;
            Version version;
            if (!int.TryParse(args[1], out parentPid) || parentPid <= 0 ||
                !Regex.IsMatch(args[2], @"\A[0-9a-f]{64}\z") || !Version.TryParse(args[3], out version)) return 87;
            string root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), Name + " Setup Cache");
            string dest = Path.Combine(root, Setup);
            try {
                using (var parent = Process.GetProcessById(parentPid))
                    if (!parent.WaitForExit(30000)) throw new IOException("The installed update helper is still running.");
            } catch (ArgumentException) { /* original helper already exited */ }
            try {
                if (!new WindowsPrincipal(WindowsIdentity.GetCurrent()).IsInRole(WindowsBuiltInRole.Administrator) ||
                    !String.Equals(Path.GetDirectoryName(Application.ExecutablePath), root, StringComparison.OrdinalIgnoreCase) ||
                    !ProtectedCache(new DirectoryInfo(root)) ||
                    (File.GetAttributes(dest) & FileAttributes.ReparsePoint) != 0)
                    throw new InvalidDataException("Invalid protected setup cache.");
                // Arguments identify the handoff, never authorize the payload.
                var channel = Channel();
                var current = Check(channel);
                if (!SameOffer(current, version, args[2]) || Channel() != channel)
                    throw new InvalidDataException("The selected release changed. Check for updates again.");
                int code;
                using (var file = File.Open(dest, FileMode.Open, FileAccess.Read, FileShare.Read)) {
                    var info = FileVersionInfo.GetVersionInfo(dest);
                    if (!Matches(file, current.File) ||
                        info.ProductName != Name || info.FileVersion != version + ".0")
                        throw new InvalidDataException("Staged setup verification failed.");
                    // Keep the verified cache artifact stable while CreateProcess starts it.
                    code = RunSetup(dest, root, Process.Start);
                }
                Registry.SetValue(Key, "LastSetupExitCode", code);
                if (code == 0) return 0;
                MessageBox.Show(SetupResult(code), Name + (code == 3010 || code == 1641 ? " update requires restart" : " update"),
                    MessageBoxButtons.OK, code == 3010 || code == 1641 ? MessageBoxIcon.Information : MessageBoxIcon.Warning);
                return code;
            } catch (Exception error) {
                Registry.SetValue(Key, "LastSetupExitCode", 1);
                MessageBox.Show(error.Message, Name + " update failed", MessageBoxButtons.OK, MessageBoxIcon.Error);
                return 1;
            }
        }
        [STAThread]
        static int Main(string[] args) {
            bool background = args.Length == 2 && args[0] == "/watch";
            try {
                if (args.Length == 4 && args[0] == "/setup-worker") {
                    int result = RunWorker(args);
                    Registry.SetValue(Key, "LastSetupExitCode", result);
                    return result;
                }
                if (args.Length == 0) {
                    using (var form = new Form { Text = Name + " installer updates", Width = 455, Height = 210,
                        StartPosition = FormStartPosition.CenterScreen, FormBorderStyle = FormBorderStyle.FixedDialog, MaximizeBox = false }) {
                        var choice = new ComboBox { Left = 20, Top = 85, Width = 190, DropDownStyle = ComboBoxStyle.DropDownList };
                        choice.Items.AddRange(new[] { Off, Stable, Preview });
                        choice.SelectedIndex = Math.Max(0, choice.Items.IndexOf(Channel()));
                        var save = new Button { Left = 240, Top = 83, Width = 160, Text = "Save", DialogResult = DialogResult.OK };
                        form.Controls.Add(new Label {Left = 20, Top = 18, Width = 395, Height = 60,
                            Text = "Automatically install newer versions of " + Name + " after you close it. Windows may ask for administrator approval. Pre-Release includes test builds. This does not change module updates." });
                        form.Controls.Add(choice); form.Controls.Add(save); form.AcceptButton = save;
                        if (form.ShowDialog() == DialogResult.OK) {
                            Registry.SetValue(Key, "LastCheck", 0L, RegistryValueKind.QWord);
                            Registry.SetValue(Key, "Channel", choice.SelectedItem);
                        }
                    }
                    return 0;
                }
                if (!background && !(args.Length == 1 && args[0] == "/upgrade")) return 87;
                var channel = Channel();
                if (channel != Stable && channel != Preview) return 0;
                if (background) {
                    var last = Registry.GetValue(Key, "LastCheck", 0L);
                    long elapsed = DateTime.UtcNow.Ticks - (last is long ? (long)last : 0);
                    if (elapsed >= 0 && elapsed < TimeSpan.TicksPerDay) return 0;
                    using (var parent = WatchParent(int.Parse(args[1]))) {
                        var available = Check(channel);
                        if (available == null) {
                            if (Channel() == channel) Registry.SetValue(Key, "LastCheck", DateTime.UtcNow.Ticks, RegistryValueKind.QWord);
                            return 0;
                        }
                        parent.WaitForExit();
                        if (parent.ExitCode != 0 || Channel() != channel) return 0;
                    }
                }
                var offer = Check(channel);
                if (offer != null && Channel() == channel) return Apply(offer, channel);
                return 0;
            } catch (Exception error) {
                if (background || (args.Length == 1 && args[0] == "/upgrade") || (args.Length == 4 && args[0] == "/setup-worker"))
                    Registry.SetValue(Key, "LastSetupExitCode", 1);
                MessageBox.Show(error.Message, Name + " update failed");
                return 1;
            }
        }
#endif
    }
}
