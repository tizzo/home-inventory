-- sqlx:no-transaction
CREATE TABLE floor_plan_suggestion_jobs (
    id UUID PRIMARY KEY,
    floor_plan_id UUID NOT NULL,
    status TEXT NOT NULL,
    suggestions TEXT,
    error TEXT,
    created_by UUID NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
