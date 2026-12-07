// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::linux_patch_review::{
    AnalysisStage, LinuxPatchReviewState, StageConcernsOutput,
    append_stage_dismissed_concerns_with_prompts, append_stage_items_with_prompts,
    build_combined_analysis_stage, collect_stage_prompts, resolve_combined_stage_effort,
    resolve_stage_effort, series_context_placeholder, with_series_context,
};
use super::qemu_patch_review::{format_concerns_feedback, validate_concerns_output};
use crate::workflow::{
    ExecutableStage, OutputFormat, PromptTemplate, Stage, StagePolicy, ToolScope,
};

pub(super) struct AnalysisProfile {
    pub stages: &'static [AnalysisStage],
    pub concern_schema: &'static str,
    pub system_prompt: fn(bool) -> PromptTemplate<LinuxPatchReviewState>,
    pub required: bool,
}

fn analysis_stage(
    profile: &AnalysisProfile,
    def: &'static AnalysisStage,
    max_turns: usize,
    temperature: f32,
    reasoning_effort: Option<crate::ai::ReasoningEffort>,
) -> Box<dyn ExecutableStage<LinuxPatchReviewState>> {
    let series_context = series_context_placeholder(def.wants_series_context);
    let mut user_template = PromptTemplate::<LinuxPatchReviewState>::new(format!(
        "{}{}\n\n{}",
        def.instruction, series_context, profile.concern_schema
    ));

    for guide in def.guides {
        user_template = user_template.include_file(*guide);
    }

    let user_template = with_series_context(user_template, def.wants_series_context);

    let stage = Stage::builder(def.name);
    let stage = if profile.required {
        stage.required()
    } else {
        stage
    };
    Box::new(
        stage
            .system_prompt((profile.system_prompt)(def.uses_commit_log))
            .user_prompt(user_template)
            .output_format(
                OutputFormat::json()
                    .with_validator(validate_concerns_output)
                    .with_feedback_formatter(format_concerns_feedback),
            )
            .policy(StagePolicy {
                tools: ToolScope::All,
                max_turns,
                temperature,
                reasoning_effort,
                ..Default::default()
            })
            .reduce(
                move |state: &mut LinuxPatchReviewState, out: StageConcernsOutput| {
                    let prompts = collect_stage_prompts(&state.selected_guides, def.guides);
                    append_stage_items_with_prompts(
                        &mut state.all_concerns,
                        &out.concerns,
                        def.name,
                        "General",
                        &prompts,
                    );
                    append_stage_dismissed_concerns_with_prompts(
                        &mut state.all_dismissed_concerns,
                        &out.dismissed_concerns,
                        def.name,
                        &prompts,
                    );
                },
            )
            .build(),
    )
}

pub(super) fn resolve(
    profile: &AnalysisProfile,
    state: &LinuxPatchReviewState,
    max_turns: usize,
    temperature: f32,
) -> Vec<Box<dyn ExecutableStage<LinuxPatchReviewState>>> {
    let (use_combined, selected_defs) =
        crate::workflows::linux_patch_review::select_analysis_stages(state, profile.stages);
    let mut stages = Vec::new();
    if use_combined {
        if !selected_defs.is_empty() {
            let effort = resolve_combined_stage_effort(state);
            stages.push(build_combined_analysis_stage(
                selected_defs,
                profile.system_prompt,
                profile.concern_schema,
                false,
                validate_concerns_output,
                format_concerns_feedback,
                max_turns,
                temperature,
                effort,
            ));
        }
    } else {
        for def in selected_defs {
            let effort = resolve_stage_effort(state, def.name);
            stages.push(analysis_stage(profile, def, max_turns, temperature, effort));
        }
    }
    stages
}
