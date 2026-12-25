$ErrorActionPreference = 'Stop'
try {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'An elevated administrator or SYSTEM account is required'
    }
    $sid = [Security.Principal.SecurityIdentifier]
    $allowed = @('S-1-5-18', 'S-1-5-32-544')
    $trustedInstaller = 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
    # Check that an unprivileged account cannot replace an existing ancestor.
    $parent = [IO.DirectoryInfo]::new([Environment]::GetFolderPath('CommonApplicationData'))
    if ($parent.Root.FullName -notmatch '^[A-Za-z]:\\$' -or [IO.DriveInfo]::new($parent.Root.FullName).DriveType -ne 'Fixed') { throw 'Local protected storage is required' }
    for ($node = $parent; $null -ne $node; $node = $node.Parent) {
        if (!$node.Exists -or ($node.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Invalid ancestor' }
        $acl = $node.GetAccessControl()
        if (($allowed + $trustedInstaller) -notcontains $acl.GetOwner($sid).Value) { throw 'Untrusted ancestor owner' }
        foreach ($rule in $acl.GetAccessRules($true, $true, $sid)) {
            if ($rule.AccessControlType -ne 'Allow' -or ($rule.PropagationFlags -band 2)) { continue }
            # Reject deletion, changing attributes or ACLs, and generic full access.
            if (($rule.FileSystemRights.value__ -band 0x100D0150) -and
                ($allowed + $trustedInstaller) -notcontains $rule.IdentityReference.Value) { throw 'Writable ancestor' }
        }
    }
    $dir = [IO.DirectoryInfo]::new([IO.Path]::Combine($parent.FullName, 'Vibeshine.ProtectedState'))
    if (!$dir.Exists) {
        $acl = [Security.AccessControl.DirectorySecurity]::new()
        $acl.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;RC;;;OW)')
        $dir.Create($acl)
    }
    function Assert-Restricted($item, $isRoot) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Unexpected reparse point' }
        $acl = $item.GetAccessControl()
        $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
        if (($isRoot -and $allowed -notcontains $descriptor.Owner.Value) -or $null -eq $descriptor.DiscretionaryAcl) { throw 'Invalid descriptor' }
        if ($isRoot -and !$acl.AreAccessRulesProtected) { throw 'Unexpected inheritance' }
        # OWNER RIGHTS with READ_CONTROL suppresses the owner's implicit
        # WRITE_DAC, even when an elevated user's SID owns a new SQLite journal.
        $limitedOwner = $false
        foreach ($ace in $descriptor.DiscretionaryAcl) {
            if ($ace.SecurityIdentifier.Value -eq 'S-1-3-4' -and $ace.AceType -eq 'AccessAllowed' -and $ace.AccessMask -eq 0x20000) {
                if (($isRoot -and $ace.AceFlags.value__ -eq 3) -or (!$isRoot -and !($ace.AceFlags.value__ -band 8))) { $limitedOwner = $true }
                continue
            }
            if ($ace.AceType -ne 'AccessAllowed' -or $allowed -notcontains $ace.SecurityIdentifier.Value) { throw 'Unexpected access grant' }
        }
        if (!$limitedOwner) { throw 'Missing owner-rights restriction' }
        # A newly created journal must inherit access exclusively from this directory.
        if ($isRoot) {
            foreach ($who in $allowed) {
                $found = $false
                foreach ($ace in $descriptor.DiscretionaryAcl) {
                    if ($ace.SecurityIdentifier.Value -eq $who -and $ace.AceFlags.value__ -eq 3 -and
                        ($ace.AccessMask -band 0x1F01FF) -eq 0x1F01FF) { $found = $true }
                }
                if (!$found) { throw 'Missing inheritable access grant' }
            }
        }
    }
    $dir.Refresh()
    Assert-Restricted $dir $true
    foreach ($file in $dir.GetFileSystemInfos()) {
        if ($file -isnot [IO.FileInfo]) { throw 'Unexpected directory' }
        Assert-Restricted $file $false
    }
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    [Console]::Write($dir.FullName)
} catch { exit 1 }
