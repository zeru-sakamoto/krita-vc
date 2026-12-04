import { AppShell } from "./components/shell/AppShell";
import { ArtistModeProvider } from "./lib/artistMode";
import { LegacyHistoryProvider } from "./lib/legacyHistory";
import { MapRowLengthProvider } from "./lib/mapRowLength";
import { AuthorNameProvider } from "./lib/authorName";
import { ThemeProvider } from "./lib/theme";
import { RepositoryProvider } from "./lib/repository";
import { WindowChromeProvider } from "./lib/windowChrome";
import { CpuBudgetProvider } from "./lib/cpuBudget";
import { DiscordPresenceProvider } from "./lib/discordPresence";
import { ToastProvider } from "./lib/toast";
import { RightClickGuard } from "./lib/rightClickGuard";
import { TourProvider } from "./lib/tour";
import { OnboardingProvider } from "./lib/onboarding";

function App() {
  return (
    <ToastProvider>
      <RightClickGuard />
      <RepositoryProvider>
        <ThemeProvider>
          <ArtistModeProvider>
            <LegacyHistoryProvider>
              <MapRowLengthProvider>
                <AuthorNameProvider>
                  <WindowChromeProvider>
                    <CpuBudgetProvider>
                      <DiscordPresenceProvider>
                        <OnboardingProvider>
                          <TourProvider>
                            <AppShell />
                          </TourProvider>
                        </OnboardingProvider>
                      </DiscordPresenceProvider>
                    </CpuBudgetProvider>
                  </WindowChromeProvider>
                </AuthorNameProvider>
              </MapRowLengthProvider>
            </LegacyHistoryProvider>
          </ArtistModeProvider>
        </ThemeProvider>
      </RepositoryProvider>
    </ToastProvider>
  );
}

export default App;
