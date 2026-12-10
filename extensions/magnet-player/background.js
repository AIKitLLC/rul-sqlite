// Rulite Magnet Player — toolbar action opens the player as a full
// extension page (the player UI needs room; a popup is too small).
// Deliberately permission-minimal: no "tabs" permission, so we always
// open a fresh tab instead of querying for an existing one.
chrome.action.onClicked.addListener(() => {
  chrome.tabs.create({ url: chrome.runtime.getURL("player.html") });
});
