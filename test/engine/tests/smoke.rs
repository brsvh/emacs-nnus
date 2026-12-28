// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! Smoke integration tests verifying workspace and fixture wiring.

#[test]
fn workspace_core_and_fixtures_are_reachable() {
    assert_eq!(nnus_core::PACKAGE_NAME, "nnus");
    assert!(!nnus_core::PACKAGE_VERSION.is_empty());
    assert!(nnus_test_support::fixtures_dir().ends_with("fixtures"));
}
