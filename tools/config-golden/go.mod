// Генератор эталонов для golden-тестов крейта ulov-config.
// Берёт пакет app прямо из соседнего ../../../jacred-go.
module configgolden

go 1.26

require jacred v0.0.0

replace jacred => ../../../jacred-go
