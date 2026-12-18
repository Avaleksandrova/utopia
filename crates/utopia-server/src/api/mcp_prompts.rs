use super::{forms, invalid, ops, ApiResult, Form, Plan, Request};
use super::forms::{compact, label_part};
use serde_json::{json, Value};

pub(super) struct Answers {
    actions: Vec<(String, &'static str)>,
    facts: Vec<(String, String)>,
}

impl Answers {
    // Only the labels sent with this approval can resolve to actions or fact IDs.
    pub(super) fn decode(self, answer: &mut Value) {
        if answer["action"] != "accept" {
            return;
        }
        let Some((_, action)) = self.actions.iter().find(|(s, _)| answer["choice"] == *s) else {
            *answer = json!({"action":"invalid"});
            return;
        };
        answer["choice"] = json!(action);
        if !self.facts.is_empty() {
            let field = &answer["fields"]["fact_id"];
            let id = self.facts.iter()
                .find(|(s, _)| *field == *s)
                .map(|(_, id)| id);
            answer["fields"]["fact_id"] = json!(id);
        }
    }
}

fn text(v: &Value) -> &str {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("—")
}

fn label(v: &Value) -> String {
    label_part(text(v))
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn first<'a>(v: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter()
        .map(|k| &v[*k])
        .find(|s| s.as_str().is_some_and(|s| !s.trim().is_empty()))
        .unwrap_or(&Value::Null)
}

fn destination(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| text(&v["folder"]))
}

fn details(v: &Value, fields: &[(&str, &str)]) -> String {
    fields.iter().filter_map(|(key, name)| {
        let joined;
        let value = if let Some(items) = v[*key].as_array() {
            joined = items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            joined.as_str()
        } else {
            v[*key].as_str()?.trim()
        };
        (!value.is_empty()).then(|| format!("{name} «{}».", compact(value, 200)))
    }).collect::<Vec<_>>().join(" ")
}

type Prompt = (&'static str, String, String);

pub(super) fn build(req: &Request, plan: &Plan, kb: &str) -> ApiResult<(Form, Answers)> {
    let d = &plan.data;
    let mut extra = plan.extra.clone();
    let mut choices: Vec<String> = plan.choices.iter().map(|s| (*s).to_owned()).collect();
    let mut facts = Vec::new();
    let (message, title, description) = match req {
        Request::CreateFolder { name, .. } => (
            "Новая папка",
            format!("Создать папку «{name}»?"),
            format!("Расположение — «{}».", destination(&d["Родитель"]))
        ),
        Request::UploadDocumentFromUrl { .. } => {
            let files = rows(&d["Файлы"]);
            let list = files.iter()
                .map(|file| {
                    format!("«{}» ({})", text(&file["Документ"]), text(&file["Хранилище"]))
                })
                .collect::<Vec<_>>()
                .join(", ");
            (
                "Загрузка документов",
                format!("Загрузить в «{}» и запустить обработку?", destination(&d["Папка"])),
                format!("Файлов в запросе — {}. {list}", files.len())
            )
        }
        Request::ApplyOntologyImport { .. } => (
            "Импорт онтологии",
            format!("Импортировать «{}»?", text(&d["filename"])),
            text(&d["Импорт"]).to_owned()
        ),
        Request::ReprocessDocument { .. } => (
            "Повторная обработка",
            format!("Заново обработать «{}»?", text(&d["Документ"])),
            format!("Текущее состояние документа — {}, извлечение графа — {}.", text(&d["status"]), text(&d["graph_status"]))
        ),
        Request::PreviewTypeResolution {} => (
            "Подбор типов",
            "Подобрать типы сущностей?".into(),
            text(&d["Операция"]).to_owned()
        ),
        Request::RunConsistencyCheck {} => (
            "Проверка графа",
            "Проверить согласованность графа?".into(),
            "Результаты обновят очереди нарушений и дефектов.".into()
        ),
        Request::RequestOntologyDecision { target, .. } => ontology(target, d),
        Request::RequestReviewDecision { queue, .. } => {
            review(queue, d, &mut choices, &mut extra, &mut facts)?
        }
        _ => return Err(invalid("Для этой операции нет формы согласования.").into()),
    };
    let mut context = format!("База «{kb}». {description}");
    if let Some(advice) = d["Рекомендация агента"].as_str() {
        context.push_str(&format!(
            "\nСовет агента — «{}». Обоснование — «{}».",
            compact(advice, 240), compact(text(&d["Обоснование"]), 420)
        ));
    }
    let actions = choices.iter()
        .cloned()
        .zip(plan.choices.iter().copied())
        .collect();
    let form = Form {
        message: message.to_owned(),
        title,
        description: Some(context),
        key: String::new(),
        choices,
        extra,
    };
    Ok((form, Answers { actions, facts }))
}

fn ontology(target: &ops::Target, d: &Value) -> Prompt {
    match target {
        ops::Target::Proposal { section, key } => {
            let proposal = &d["proposal"];
            let section = match section.as_str() {
                "entity_types" => "тип сущности",
                "relation_types" => "тип связи",
                "attribute_types" => "атрибут",
                "map_to" => "привязку",
                other => other,
            };
            (
                "Предложение по онтологии",
                format!("Добавить {section} «{key}»?"),
                details(proposal, &[("label", "Название"), ("description", "Описание"),
                    ("domains", "Область"), ("ranges", "Значения"), ("parents", "Родители"),
                    ("datatype", "Тип данных"), ("existing", "Цель привязки")])
            )
        }
        ops::Target::Refinement { .. } => {
            let pair = &d["Правило уточнения типа"];
            let entities = rows(&d["Изменить сейчас"]);
            let effect = if entities.is_empty() {
                "Сейчас ни одна сущность не изменится.".into()
            } else {
                format!("Сразу изменить тип у следующих сущностей ({} шт.) — {}.", entities.len(), names(entities))
            };
            (
                "Уточнение типа",
                format!("Разрешить уточнение «{}» → «{}»?",
                    text(first(pair, &["from_label", "from"])), text(first(pair, &["to_label", "to"]))),
                format!("Правило сохранится на будущее. {effect}")
            )
        }
        ops::Target::UndoBatch { .. } => {
            let changes = rows(&d["Изменения"]);
            (
                "Отмена изменения типов",
                "Вернуть прежние типы сущностей?".into(),
                format!("Записей в пакете — {}. {}. Правило уточнения сохранится.", changes.len(), names(changes))
            )
        }
    }
}

fn names(items: &[Value]) -> String {
    items.iter().map(|item| label(&item["name"])).collect::<Vec<_>>().join(", ")
}

fn review(
    queue: &str,
    d: &Value,
    choices: &mut [String],
    extra: &mut Value,
    facts: &mut Vec<(String, String)>
) -> ApiResult<Prompt> {
    let r = &d["item"];
    let mut prompt = match queue {
        "conflicts" => {
            extra["date"]["title"] = json!("Дата закрытия или переноса (например, 2024-02-01)");
            extra["date"]["description"] = json!("При переносе дата обязательна. При закрытии по умолчанию берётся начало нового факта. Для остальных решений оставьте поле пустым.");
            conflict(r, choices)
        }
        "violations" => {
            for choice in choices {
                if choice.as_str() == "Завершить левый факт в указанную дату" {
                    *choice = "Завершить первый факт в указанную дату".into();
                }
            }
            violation(r, extra, facts)
        }
        "duplicates" => {
            let side = |s: &Value| {
                let info = details(s, &[("type_label", "Тип"), ("disambiguator", "Уточнение")]);
                let example = rows(&s["top_facts"]).first().map(label).unwrap_or_default();
                format!("«{}». {info} {example}", label(&s["name"]))
            };
            (
                "Возможные дубликаты",
                "Эти записи описывают одну сущность?".into(),
                format!("1. {}\n2. {}", side(&r["left"]), side(&r["right"]))
            )
        }
        "merges" => (
            "История объединений",
            format!("Отменить объединение «{}» → «{}»?", label(&r["source_name"]), label(&r["target_name"])),
            details(r, &[("merged_by_name", "Автор"), ("reason", "Причина")])
        ),
        "agent" => {
            let action = match (text(&r["status"]), text(&r["action"])) {
                ("applied", "merge") => "Записи уже объединены.",
                ("applied", "keep") => "Записи оставлены раздельно.",
                (_, "merge") => "Предложено объединить записи.",
                (_, "keep") => "Предложено оставить записи раздельно.",
                _ => "Нужен выбор администратора.",
            };
            (
                "Решение по записям",
                format!("{} ↔ {}", label(&r["left"]), label(&r["right"])),
                format!("{action} {}", details(r, &[("question", "Вопрос"), ("reason", "Причина")]))
            )
        }
        "pending" | "unconfirmed" | "lowconf" => {
            if queue == "unconfirmed" {
                extra["date"]["title"] = json!("Дата завершения факта (только для завершения)");
            }
            let message = match queue {
                "pending" => "Новый факт",
                "lowconf" => "Низкая уверенность в факте",
                _ => "Неподтверждённый факт",
            };
            let predicate = first(r, &["predicate_label", "proposed_predicate", "phrase"]);
            let value = &r["object_value"];
            let object = r["object_name"].as_str().map(label_part).unwrap_or_else(|| {
                let raw = value.get("value").unwrap_or(value);
                if raw.is_number() || raw.is_boolean() {
                    raw.to_string()
                } else if raw.is_string() {
                    label(raw)
                } else {
                    label(first(value, &["summary", "text"]))
                }
            });
            let confidence = r["confidence"].as_f64()
                .map(|n| format!("Уверенность {:.0}%.", n * 100.0))
                .unwrap_or_default();
            let mut context = vec![confidence];
            for (key, prefix) in [("valid_from", "с"), ("valid_to", "до")] {
                if let Ok(date) = serde_json::from_value(r[key].clone()) {
                    let precision = r[format!("{key}_precision")].as_str();
                    context.push(format!("{prefix} {}", crate::time_text::world(date, precision)));
                }
            }
            if rows(&d["evidence"]).is_empty() {
                context.push(details(r, &[("quote", "Цитата")]));
            }
            (
                message,
                format!("{} · {} · {object}", label(&r["subject_name"]), label(predicate)),
                context.join(" ")
            )
        }
        "mappings" => (
            "Сопоставление данных",
            format!("Подтвердить источник для «{}»?", label(&r["concept_name"])),
            details(r, &[("source", "Источник"), ("table_name", "Таблица"), ("expr", "Выражение"),
                ("sql", "SQL"), ("unit", "Единица"), ("summary", "Описание")])
        ),
        "errata" => {
            let action = match text(&r["action"]) {
                "keep" => "Сохранить факт",
                "retract" => "Отозвать факт",
                "revise" => "Изменить факт",
                "add" => "Добавить факт",
                other => other,
            };
            let reason = details(r, &[("reason", "Причина"), ("detail", "Детали"), ("quote", "Цитата")]);
            let change = details(&r["proposed"], &[
                ("subject", "Субъект"), ("property", "Свойство"), ("object", "Значение")
            ]);
            (
                "Исправление факта",
                format!("{action} по документу «{}»?", label(&r["document"])),
                format!("{change} {reason}")
            )
        }
        "alignment" => {
            let message = match text(&r["kind"]) {
                "rule" => "Правило вывода",
                "kind_word" => "Назначение типа",
                _ => {
                    extra["direction"]["description"] = json!("forward — прямое, reverse — обратное");
                    extra["marks"]["description"] = json!("start — начало, end — конец, none — без границы");
                    "Привязка выражения"
                }
            };
            (
                message,
                format!("Как обработать «{}»?", label(first(r, &["kind_word", "phrase", "trigger"]))),
                details(r, &[("trigger", "Условие"), ("property_label", "Свойство"), ("reading", "Правило"),
                    ("subject_class", "Субъект"), ("object_class", "Объект"), ("examples", "Примеры")])
            )
        }
        "defects" => (
            "Дефект онтологии",
            format!("Как обработать дефект «{}»?", issue(text(&r["kind"]))),
            details(r, &[("subject_label", "Объект"), ("other_label", "Связанный объект"), ("path_labels", "Цепочка")])
        ),
        _ => return Err(invalid("Неизвестная очередь согласования.").into()),
    };
    let mut seen = std::collections::HashSet::new();
    for evidence in rows(&d["evidence"]) {
        if !seen.insert(text(&evidence["fact_id"])) {
            continue;
        }
        let fact = &evidence["fact_id"];
        let prefix = if fact == &r["old_fact_id"] {
            "Старый факт"
        } else if fact == &r["new_fact_id"] {
            "Новый факт"
        } else if fact == &r["left_fact"] {
            "Факт 1"
        } else if fact == &r["right_fact"] {
            "Факт 2"
        } else {
            "Источник"
        };
        let filename = label(&evidence["filename"]);
        let quote = label(&evidence["quote"]);
        prompt.2.push_str(&format!("\n{prefix} · {filename} · «{quote}»"));
    }
    Ok(prompt)
}

fn conflict(r: &Value, choices: &mut [String]) -> Prompt {
    let same = r["old_subject"] == r["new_subject"];
    let fact = |side: &str| {
        forms::conflict_fact(
            same,
            text(&r[format!("{side}_subject")]),
            r[format!("{side}_object")].as_str(),
            serde_json::from_value(r[format!("{side}_valid_from")].clone()).ok(),
            r[format!("{side}_valid_from_precision")].as_str()
        )
    };
    let old = fact("old");
    let new = fact("new");
    let predicate = label(&r["predicate_label"]);
    let title = if same {
        format!("{} · {predicate}", label(&r["old_subject"]))
    } else {
        predicate
    };
    for choice in choices {
        match choice.as_str() {
            "Закрыть старый факт" => *choice = format!("Закрыть старый факт — {old}"),
            "Перенести начало нового факта на указанную дату" => {
                *choice = format!("Перенести начало нового факта — {new}")
            }
            "Отклонить новый факт" => *choice = format!("Отклонить новый факт — {new}"),
            _ => {}
        }
    }
    (
        "Конфликт фактов",
        title,
        format!("Старый факт — {old}. Новый факт — {new}.")
    )
}

fn violation(r: &Value, extra: &mut Value, facts: &mut Vec<(String, String)>) -> Prompt {
    let mut add = |id: &Value, value: &Value| {
        if let Some(id) = id.as_str() {
            if !facts.iter().any(|(_, known)| known == id) {
                let name = format!("Факт {} — {}", facts.len() + 1, compact(text(value), 160));
                facts.push((name, id.to_owned()));
            }
        }
    };
    add(&r["left_fact"], &r["left_text"]);
    add(&r["right_fact"], &r["right_text"]);
    if r["left_fact"] != r["right_fact"] {
        for step in rows(&r["path"]) {
            add(&step["id"], &step["text"]);
        }
    }
    let labels: Vec<_> = facts.iter().map(|(name, _)| name.as_str()).collect();
    extra["fact_id"] = json!({
        "type":"string",
        "title":"Какой факт отозвать?",
        "description":"Выберите факт только для действия «Отозвать указанный факт».",
        "enum":labels
    });
    if r["kind"] == "derived_contradiction" {
        extra["date"]["title"] = json!("Дата завершения первого факта (только для завершения)");
    }
    let mut title = issue(text(&r["kind"])).to_owned();
    if let Some(predicate) = r["predicate"].as_str() {
        title.push_str(&format!(" · {}", label_part(predicate)));
    }
    let description = match r["kind"].as_str() {
        Some("derived_contradiction") => {
            "Чтобы завершить первый факт, укажите дату. Для отзыва выберите факт в списке."
        }
        _ => "Чтобы отозвать факт, выберите его в списке. Для остальных решений выбор факта не нужен.",
    };
    ("Нарушение в графе", title, description.into())
}

fn issue(kind: &str) -> &str {
    match kind {
        "functional" => "Несколько значений одного свойства",
        "inverse_functional" => "Одно значение у нескольких объектов",
        "self_loop" => "Связь объекта с самим собой",
        "asymmetry" => "Встречные связи",
        "cycle" => "Цикл связей",
        "signature" => "Тип не соответствует свойству",
        "derived_contradiction" => "Противоречие с выведенным фактом",
        "symmetric_and_asymmetric" => "Несовместимые требования к симметрии",
        "transitive_and_functional" => "Сочетание транзитивности и функциональности",
        "subclass_cycle" => "Цикл в иерархии классов",
        "disjoint_with_ancestor" => "Класс несовместим с предком",
        "inherits_disjoint" => "Наследование несовместимых классов",
        "inverse_of_itself" => "Свойство обратно самому себе",
        "inverse_not_mutual" => "Несогласованные обратные свойства",
        "sub_property_cycle" => "Цикл в иерархии свойств",
        "rules_disagree" => "Противоречие между правилами",
        _ => kind,
    }
}
