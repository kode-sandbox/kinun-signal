-- Enable Row Level Security (RLS) on all public tables to resolve the
-- Supabase security advisor warning (rls_disabled_in_public).
-- The backend connects directly via sqlx as the table owner, which bypasses
-- RLS automatically and remains unaffected. Leaving no policies defined denies
-- all access via PostgREST for anon and authenticated roles by default.

ALTER TABLE watchlists ENABLE ROW LEVEL SECURITY;
ALTER TABLE theoretical_prices ENABLE ROW LEVEL SECURITY;
ALTER TABLE daily_prices ENABLE ROW LEVEL SECURITY;
ALTER TABLE alert_logs ENABLE ROW LEVEL SECURITY;

ALTER TABLE jp_watchlists ENABLE ROW LEVEL SECURITY;
ALTER TABLE jp_theoretical_prices ENABLE ROW LEVEL SECURITY;
ALTER TABLE jp_daily_prices ENABLE ROW LEVEL SECURITY;
ALTER TABLE jp_alert_logs ENABLE ROW LEVEL SECURITY;
