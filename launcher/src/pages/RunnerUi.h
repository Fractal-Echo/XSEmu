#pragma once

#include "core/RunnerManager.h"

#include <QList>
#include <QString>

class Badge;
class QWidget;
class Services;

// Pieces every runner surface shares (Runners page, the "Runs with" picker, launch errors).
namespace RunnerUi {

QString owner(const RunnerSpec& spec);        // "avatarmanz"; "built in" for XSEmu. Local: its git owner, or "local folder"
// "VIctory-NVIDIA — Water build" for a custom runner with a description; the plain name otherwise.
// With a context (every runner shown next to it), colliding custom runners also name their
// source: "VIctory-NVIDIA — Water build (VIctory-NVIDIA)".
QString displayName(const RunnerSpec& spec);
QString displayName(const RunnerSpec& spec, const QList<const RunnerSpec*>& context);
// "" when spec's display name is unique in context, else the source detail that tells
// colliding custom runners apart (the local folder, or the repository for a remote one).
QString disambiguator(const RunnerSpec& spec, const QList<const RunnerSpec*>& context);
// "github.com/owner/name · pinned c9c932c · GPL-3.0", and when a newer release is known:
// "github.com/owner/name · pinned v0.2.0, latest v0.2.1 available · GPL-3.0".
// A local runner names its folder instead: "C:\Games\VIctory · pinned local".
QString repoLine(const RunnerSpec& spec, const QString& latest = {});
// The Source row for a runner's card and dialogs: its repository, or its folder when local.
QString sourceLine(const RunnerSpec& spec);
QString provenance(const RunnerSpec& spec);   // "Community build, pinned version. Built from source on this PC."
Badge* vendorBadge(const RunnerSpec& spec);   // nullptr when the runner has no badge
// The badge on the recommended runner: "Recommended for low-VRAM GPUs" when the card's VRAM won it.
QString recommendedBadge(const Runners::Recommendation& rec);
// The card line for a runner Windows 10 cannot start yet ("", when it can), and the full sentence its
// tooltip carries.
QString runtimeWarning(const RunnerSpec& spec);
QString runtimeWarningDetail(const RunnerSpec& spec);
void updatePrecacheBadge(Badge* badge, const RunnerSpec& spec, bool coreWarmupEnabled);
Badge* statusBadge(const RunnerManager::Status& status, bool isDefault);
void updateStatusBadge(Badge* badge, const RunnerManager::Status& status);
// What the runner's card says under its status ("v0.2.1 · installed 26 Nov · 186 MB", "Builds from source on this PC").
QString statusDetail(Services& s, const RunnerSpec& spec, const RunnerManager::Status& status);
// A version as a person reads it: "v0.2.1", or "commit 1a2b3c4" for a source build.
QString versionLabel(const RunnerSpec& spec, const QString& version);
// The recommendation for this PC, computed from the real GPU, RAM and install states.
Runners::Recommendation recommendation(Services& s);
// The curated runners in display order: `first` (an install in progress), XSEmu, the recommended one,
// installed ones, then the rest.
QList<const RunnerSpec*> displayOrder(Services& s, const QString& first = {});

// "Install Kelvaroq?": what will be downloaded or built (the update, the installed version again, or
// the pin), its licence, its check, a warning when it is tuned for another GPU vendor than this PC's,
// then Install. The install starts from the dialog through installConfirmed(); confirmed() runs as it
// starts, before its first step, so a caller can record it before a synchronous failure reports it.
void confirmInstall(QWidget* window, Services& s, const QString& runnerId, std::function<void()> confirmed = {});

// "Change where VIctory is kept": where it is now, the folder it moves to (a folder picker) and the
// free space there with a warning when it is low, Move or Rebuild there for an installed runner, and
// why it can't move now (installing, building, running). proposed pre-fills the new folder.
void changeLocation(QWidget* window, Services& s, const QString& runnerId, const QString& proposed = {});

// Forgets a user-added runner: its entry, its location and switches, a default that named it (to this
// PC's recommended runner) and the games that chose it. Its files stay on disk. False with *error when
// it is a curated runner or busy.
bool removeCustomRunner(Services& s, const QString& runnerId, QString* error = nullptr);
// "Remove VIctory?": asked only while the runner is still installed; a missing or failed one is
// removed at once, since there are no files left to lose.
void confirmRemoveCustomRunner(QWidget* window, Services& s, const QString& runnerId);
// "Find VIctory's folder": a folder picker for a runner whose folder is gone, pointing it at the
// folder it moved to (its own folder, or the folder that now holds it). The entry stays.
void locateCustomRunner(QWidget* window, Services& s, const QString& runnerId);

// "Versions of Kelvaroq": the recent releases of its repository (or the tags and commits of a source
// build), newest first, the pinned one marked and the installed one named; Install on a row asks
// confirmVersion() for exactly that version. The list is fetched when the dialog opens and cached.
void openVersionPicker(QWidget* window, Services& s, const QString& runnerId);
// "Install v0.2.1?": the version a picker row named, its integrity, and a note when it is older than
// the installed copy; installs exactly that entry through RunnerManager::installChosen(). starting()
// runs once the install is accepted, so the picker can close itself.
void confirmVersion(QWidget* window, Services& s, const QString& runnerId, const RunnerUpdate::Entry& version,
                    std::function<void()> starting = {});

}
