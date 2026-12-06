//go:build windows

package main

import (
	"os"
	"path/filepath"
	"testing"

	"golang.org/x/sys/windows"
)

func TestWritePrivateFileWindowsACL(t *testing.T) {
	path := filepath.Join(t.TempDir(), "runtime.json")
	want := `{"pid":1234,"token":"secret"}`
	if err := writePrivateFile(path, []byte(want)); err != nil {
		t.Fatalf("writePrivateFile: %v", err)
	}

	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("ReadFile: %v", err)
	}
	if string(got) != want {
		t.Fatalf("content mismatch: got %q want %q", string(got), want)
	}

	sd, err := windows.GetNamedSecurityInfo(
		path,
		windows.SE_FILE_OBJECT,
		windows.OWNER_SECURITY_INFORMATION|windows.DACL_SECURITY_INFORMATION,
	)
	if err != nil {
		t.Fatalf("GetNamedSecurityInfo: %v", err)
	}

	ctrl, _, err := sd.Control()
	if err != nil {
		t.Fatalf("sd.Control: %v", err)
	}
	if ctrl&windows.SE_DACL_PROTECTED == 0 {
		t.Fatalf("expected SE_DACL_PROTECTED flag on runtime.json DACL, control=%#x", ctrl)
	}

	tu, err := windows.GetCurrentProcessToken().GetTokenUser()
	if err != nil {
		t.Fatalf("GetTokenUser: %v", err)
	}
	owner, _, err := sd.Owner()
	if err != nil {
		t.Fatalf("sd.Owner: %v", err)
	}
	if !owner.Equals(tu.User.Sid) {
		t.Fatalf("owner SID mismatch: got %v want %v", owner, tu.User.Sid)
	}

	dacl, defaulted, err := sd.DACL()
	if err != nil {
		t.Fatalf("sd.DACL: %v", err)
	}
	if dacl == nil || defaulted {
		t.Fatalf("expected explicit non-nil DACL, got dacl=%v defaulted=%v", dacl, defaulted)
	}
}
